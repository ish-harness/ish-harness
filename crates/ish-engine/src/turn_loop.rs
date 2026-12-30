use super::*;
use crate::data_plane::{
    sanitize_literal_tool_arguments, sanitize_literal_tool_arguments_async,
    sanitize_resolved_secret_arguments, sanitize_resolved_secret_arguments_async,
};
use crate::history_shape::object_arguments;
use std::future::Future;
use tokio_util::sync::CancellationToken;

use crate::batch::ToolPartsCompletion;
use crate::compaction::CompactionError;
use crate::model_adapter::{classify_failure, reply_meta, FailureKind, ModelSummarizer};
use crate::replies::{ReplyDecision, ReplyFacts, ReplyState};
use crate::stuck::StuckGuard;
use crate::types::{parts_text, MessagePart, StopReason, Warning};
use crate::window::ReplyLimitDecision;
use crate::window_runtime::WindowRuntime;
use ish_data_plane::masking::secret_tokens_in;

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

/// The tool name under which the repeated-call guard knows a call written as text that did not
/// parse (it names no tool for certain).
const TEXT_CALL: &str = "<text tool call>";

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

/// The `usage` event of one billed call or attempt.
pub(crate) fn usage_data(usage: &ModelUsage) -> serde_json::Value {
    serde_json::json!({
        "prompt_tokens": usage.prompt_tokens,
        "completion_tokens": usage.completion_tokens,
        "cached_tokens": usage.cached_prompt_tokens,
        "cache_write_tokens": usage.cache_write_tokens,
        "reasoning_tokens": usage.reasoning_tokens,
        "cost_usd": usage.estimated_cost_usd,
    })
}

pub(crate) fn emit_warning(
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

/// Tool warnings that state a fact about the host, the same for every call: a run is told each once.
const ONCE_A_RUN: [&str; 3] = [
    "supervisor_fallback",
    "cgroup_unavailable",
    "memory_limit_unavailable",
];

/// Model reply warnings that would repeat on every later call of a run (a dropped temperature,
/// thinking left out of a rewritten history): a run is told each once.
const REPLY_ONCE_A_RUN: [&str; 2] = ["thinking_dropped", "temperature_dropped"];

/// Reports the warnings a tool call raised. A fact about the host ([`ONCE_A_RUN`]) is reported once per run;
/// every other code is reported per occurrence.
pub(crate) fn emit_tool_warnings(
    on_event: &mut Option<&mut (dyn FnMut(crate::types::StreamEvent) + Send)>,
    warnings: &mut Vec<Warning>,
    tool_warnings: Vec<ish_data_plane::tool_backend::ToolWarning>,
) {
    for tool_warning in tool_warnings {
        if ONCE_A_RUN.contains(&tool_warning.code.as_str())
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
    /// Some call's part of `cost_usd` is a guess: nobody gave the rates, or the provider reported
    /// no usage. Only the session's meter asks; no result, event or checkpoint carries it.
    pub(crate) guessed_price: bool,
}

impl Default for UsageTotals {
    fn default() -> Self {
        Self {
            prompt_tokens: 0,
            completion_tokens: 0,
            reasoning_tokens: 0,
            cost_usd: 0.0,
            cost_estimate_complete: true,
            guessed_price: false,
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
        self.guessed_price |= delta.guessed_price;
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
    /// The run was compacted: its history no longer starts with the one it was given.
    compacted: bool,
    /// Positions of the summary calls in the run's `model_usages`.
    summary_calls: Vec<usize>,
}

/// The totals of one run, shared with the runs it starts. Every addition goes to this run and
/// then to the run that started it, so a nested run's usage reaches each enclosing run exactly
/// once, also when the nested run fails or is cancelled before it returns a result. An enclosing
/// run that has already ended takes nothing more and is passed over.
pub(crate) struct RunUsage {
    state: parking_lot::Mutex<UsageState>,
    parent: Option<Arc<RunUsage>>,
    /// Totals kept beside the chain of enclosing runs, for a scope between two of them: what
    /// reaches this scope is added there too (a session's cost, [`crate::meter`]).
    tally: Option<Arc<RunUsage>>,
    limits: BudgetLimits,
    /// What holds the work it delegated to another task, once it has delegated some.
    pub(crate) carried: std::sync::OnceLock<Arc<crate::usage_scopes::Carried>>,
}

impl RunUsage {
    fn new(parent: Option<Arc<RunUsage>>, limits: BudgetLimits) -> Arc<Self> {
        Arc::new(Self {
            state: parking_lot::Mutex::new(UsageState {
                totals: UsageTotals::default(),
                closed: false,
                forwarded: UsageTotals::default(),
                pricing_error: None,
                compacted: false,
                summary_calls: Vec::new(),
            }),
            parent,
            tally: None,
            limits,
            carried: Default::default(),
        })
    }

    /// A scope under the run [`Self::begin`] would start under, that also adds to `tally`.
    pub(crate) fn tallied(usage_scope: Option<&str>, tally: Arc<RunUsage>) -> Arc<Self> {
        let mut scope = Self::begin(BudgetLimits::default(), usage_scope);
        if let Some(scope) = Arc::get_mut(&mut scope) {
            scope.tally = Some(tally);
        }
        scope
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
        if let Some(tally) = &self.tally {
            tally.add_nested(delta);
        }
        self.forward(delta);
        true
    }

    /// Pass an addition to the nearest enclosing run that is still open: a run that ended (a
    /// subagent that returned while a job it launched goes on) is passed over, so what the job
    /// spends still reaches the root run's totals and budget. `forwarded` counts what the direct
    /// parent took.
    fn forward(&self, delta: &UsageTotals) {
        let mut next = self.parent.as_deref();
        let mut direct = true;
        while let Some(run) = next {
            if run.add_nested(delta) {
                if direct {
                    self.state.lock().forwarded.add(delta);
                }
                return;
            }
            direct = false;
            next = run.parent.as_deref();
        }
    }

    fn note_compaction(&self) {
        self.state.lock().compacted = true;
    }

    fn note_summary_call(&self, position: usize) {
        self.state.lock().summary_calls.push(position);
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
    pub(crate) fn restore(&self, totals: UsageTotals) {
        self.state.lock().totals = totals;
    }

    /// This run and the enclosing runs its additions still reach (every open one; an ended run
    /// in between is passed over), innermost first.
    fn open_chain(&self) -> Vec<&RunUsage> {
        let mut chain = vec![self];
        let mut next = self.parent.as_deref();
        while let Some(run) = next {
            if !run.state.lock().closed {
                chain.push(run);
            }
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
    /// `guessed`: that price is a guess.
    pub(crate) fn record(
        &mut self,
        usage: ModelUsage,
        guessed: bool,
    ) -> Result<(), ModelUsageError> {
        self.run.add(&UsageTotals {
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            reasoning_tokens: usage.reasoning_tokens,
            cost_usd: usage.estimated_cost_usd.unwrap_or(0.0),
            cost_estimate_complete: usage.estimated_cost_usd.is_some(),
            guessed_price: guessed,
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
        guessed: bool,
    ) {
        let _ = self.run.add(&UsageTotals {
            prompt_tokens,
            completion_tokens,
            reasoning_tokens,
            cost_usd: cost.unwrap_or(0.0),
            cost_estimate_complete: cost.is_some(),
            guessed_price: guessed,
        });
    }

    pub(crate) fn restore(&mut self, state: &crate::config::RunnerCheckpointStateV1) {
        self.run.restore(UsageTotals {
            prompt_tokens: state.prompt_tokens,
            completion_tokens: state.completion_tokens,
            reasoning_tokens: state.reasoning_tokens,
            cost_usd: state.total_cost_usd,
            cost_estimate_complete: state.cost_estimate_complete,
            guessed_price: false,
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
    pub user_prompt: Vec<MessagePart>,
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
    pub user_prompt: Vec<MessagePart>,
    pub existing_history: Option<Vec<ChatMessage>>,
    pub on_event: Option<&'a mut (dyn FnMut(crate::types::StreamEvent) + Send)>,
    pub cancellation: Option<CancellationToken>,
    pub checkpoint: Option<RunnerCheckpointRequest>,
    pub run_span_id: String,
    pub run_usage: Arc<RunUsage>,
    pub archives: ArchiveStore,
}

/// The archives of a conversation's compactions, by the key the summary names.
pub(crate) type ArchiveStore = Arc<parking_lot::Mutex<std::collections::BTreeMap<String, String>>>;

/// The app-record collection that keeps the compaction archives of `session_id` runs.
const ARCHIVE_COLLECTION: &str = "context_archives";

#[inline]
fn is_blackboard_read_tool(name: &str) -> bool {
    name.eq_ignore_ascii_case("read_context")
        || name.eq_ignore_ascii_case("grep_context")
        || name.eq_ignore_ascii_case("read_context_slice")
}

/// Why a call that needs approval cannot be given the secret behind a placeholder of an earlier run.
fn secret_not_available(token: &str, tool: &str) -> SecurityPolicyError {
    SecurityPolicyError::General(format!(
        "The secret that '{token}' stands for is not available to '{tool}', which needs approval: configure the same secrets as the run that asked for the approval (a secret that run only found in a text cannot be given back by another process)"
    ))
}

fn is_cancelled(cancellation: Option<&CancellationToken>) -> bool {
    cancellation.is_some_and(CancellationToken::is_cancelled)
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

/// What a run and its session know to be secret, to hide in what is stored of the run.
struct StoredSecrets {
    masker: Option<ish_data_plane::masking::SecretMasker>,
    redactor: Option<Arc<ish_data_plane::redact::Redactor>>,
}

impl StoredSecrets {
    fn text(&self, mut text: String) -> String {
        if let Some(masker) = &self.masker {
            text = masker.mask(&text);
        }
        match &self.redactor {
            Some(redactor) => redactor.mask(&text),
            None => text,
        }
    }

    /// Every text in `value`.
    fn value(&self, value: &mut serde_json::Value) {
        match value {
            serde_json::Value::String(text) => *text = self.text(std::mem::take(text)),
            serde_json::Value::Array(items) => items.iter_mut().for_each(|item| self.value(item)),
            serde_json::Value::Object(members) => {
                members.values_mut().for_each(|member| self.value(member))
            }
            _ => {}
        }
    }
}

impl CoreRunner {
    /// Read in the run's own task, where its session is known.
    fn stored_secrets(&self) -> StoredSecrets {
        StoredSecrets {
            masker: self.config.secret_masker.clone(),
            redactor: ish_caps::jobs::session_redactor(),
        }
    }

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
            #[cfg_attr(test, allow(unused_mut))]
            mut on_event,
            cancellation,
            checkpoint,
            parent_context,
            parent_span_id: inherited_parent_span_id,
        } = args;
        #[cfg(test)]
        let mut checked;
        #[cfg(test)]
        let mut on_event: Option<&mut (dyn FnMut(crate::types::StreamEvent) + Send)> =
            match on_event {
                Some(inner) => {
                    checked = move |event: crate::types::StreamEvent| {
                        crate::event_schemas::stream(&event);
                        inner(event)
                    };
                    Some(&mut checked)
                }
                None => None,
            };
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
        // (after the checkpoint's identity, which is of the history as it was given)
        if let Some(history) = existing_history.as_mut() {
            object_arguments(history);
        }
        let caller_history = if session_enabled {
            existing_history.as_deref().unwrap_or_default().to_vec()
        } else {
            Vec::new()
        };
        let archives: ArchiveStore = self.config.context_archives.clone().unwrap_or_default();
        let mut persisted_session_history = Vec::new();
        if let (Some(logger), Some(session_id)) = (logger.as_ref(), session_id.as_deref()) {
            let logger = logger.clone();
            let archive_logger = logger.clone();
            let of_session = session_id.to_string();
            let session_id = session_id.to_string();
            let rows = run_sqlite_blocking("load session history", move || {
                logger
                    .get_session_messages(&session_id)
                    .map_err(|error| error.to_string())
            })
            .await
            .map_err(CoreRunnerError::SessionHistory)?;
            for (role, content, tool_calls_json, tool_call_id, name) in rows {
                let tool_calls = tool_calls_json
                    .map(|raw| serde_json::from_str(&raw))
                    .transpose()
                    .map_err(|error| {
                        CoreRunnerError::SessionHistory(format!(
                            "invalid stored tool calls: {error}"
                        ))
                    })?;
                persisted_session_history.push(ChatMessage {
                    role,
                    content,
                    name,
                    tool_calls,
                    tool_call_id,
                });
            }
            persisted_session_history =
                crate::transcript::stored_model_history(persisted_session_history);
            if !persisted_session_history.is_empty() {
                let mut combined = persisted_session_history.clone();
                combined.extend(caller_history.clone());
                existing_history = Some(combined);
            }
            if persisted_session_history.iter().any(names_archives) {
                let logger = archive_logger;
                let stored = persisted_session_history.clone();
                let loaded = run_sqlite_blocking("load context archives", move || {
                    load_session_archives(&logger, &of_session, &stored)
                })
                .await
                .map_err(CoreRunnerError::SessionHistory)?;
                archives.lock().extend(loaded);
            }
        }
        let known_archives: std::collections::HashSet<String> =
            archives.lock().keys().cloned().collect();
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
            let user_prompt = self.stored_secrets().text(parts_text(&user_prompt));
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
        // What a subagent was given is no less secret in the session it works for.
        if let (Some(redactor), Some(masker)) = (
            ish_caps::jobs::session_redactor(),
            &self.config.secret_masker,
        ) {
            redactor.follow(masker);
        }
        // (boxed: what joins a session's turn from another task is wrapped once more)
        let run = Box::pin(
            RUN_USAGE.scope(
                run_usage.clone(),
                // Nor is its place in the delegation chain lost: a background job it launches
                // starts below this run.
                crate::subagents::within_delegation(
                    Some(crate::subagents::starting_delegation(&self.config)),
                    // What its calls leave in files is masked as their results are.
                    ish_caps::jobs::with_output_masker(
                        self.config
                            .secret_masker
                            .as_ref()
                            .map(|m| Arc::new(m.into())),
                        // Boxed: a run's state is large, and every nesting would copy it.
                        Box::pin(self.run_with_history_events_inner(TurnLoopInnerArgs {
                            trace_id: trace_id.clone(),
                            system_prompt,
                            user_prompt,
                            existing_history,
                            on_event: event_callback,
                            cancellation,
                            checkpoint: checkpoint_request,
                            run_span_id: run_span_id.clone(),
                            run_usage: run_usage.clone(),
                            archives: archives.clone(),
                        })),
                    ),
                ),
            ),
        );
        let result =
            crate::usage_scopes::Carried::joined(self.config.usage_scope.as_deref(), run).await;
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
            let run_usage = run_usage.clone();
            let secrets = self.stored_secrets();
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
                    persist_run_spans(
                        &logger,
                        agent_result,
                        initial_history_len,
                        &run_usage,
                        &run_span_id,
                        &secrets,
                    );
                }
                let _ = logger.finish_trace(&trace_id, finished_at, status);
                Ok(())
            })
            .await;
        }
        // The archives are stored before the rows whose summary names them.
        if let (Some(logger), Some(session_id), Ok(_)) =
            (logger.as_ref(), session_id.as_deref(), result.as_ref())
        {
            let new: Vec<(String, serde_json::Value)> = archives
                .lock()
                .iter()
                .filter(|(key, _)| !known_archives.contains(*key))
                .map(|(key, archive)| {
                    let record = serde_json::json!({"session_id": session_id, "archive": archive});
                    (archive_record_key(session_id, key), record)
                })
                .collect();
            if !new.is_empty() {
                let logger = logger.clone();
                run_sqlite_blocking("store context archives", move || {
                    for (key, record) in &new {
                        logger
                            .put_app_record(ARCHIVE_COLLECTION, key, record)
                            .map_err(|error| format!("SessionPersistenceError: {error}"))?;
                    }
                    Ok(())
                })
                .await
                .map_err(CoreRunnerError::SessionHistory)?;
            }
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
                            content: message.content.clone(),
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
                            &message.content,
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
            archives,
        } = args;
        let start = Instant::now();
        self.validate_run_configuration()?;
        // (The prompt of a session's turn was checked before its turn started.)
        if self.config.safe_points.is_none() {
            self.config
                .guardrails
                .check_typed("input", &parts_text(&user_prompt))
                .map_err(CoreRunnerError::GuardrailViolation)?;
        }
        // Mutable register state belongs to one run. CoreRunner instances are
        // cached and can serve concurrent runs, including the same worker ID.
        let mut source_data = self.config.initial_source_data.clone();
        // Archives of earlier compactions the caller keeps (a session): the summary in the
        // history points at them, so the reader tool stays available.
        for (key, archive) in archives.lock().iter() {
            source_data.insert(key.clone(), archive.clone());
        }
        let inherited_source_data = self.config.inherited_source_data.clone();
        let mut history: Vec<ChatMessage> = Vec::new();
        if let Some(eh) = existing_history {
            history.extend(eh);
        }
        // A history a provider would refuse is refused here, with the reason, instead of failing
        // every request at the provider.
        crate::history_shape::check_tool_pairing(&history).map_err(|error| {
            CoreRunnerError::InvalidHistory(format!(
                "the history given to the run breaks the tool-call pairing: {error}"
            ))
        })?;
        if crate::history_shape::lacks_system(history.first(), system_prompt.as_deref()) {
            history.insert(0, ChatMessage::system(system_prompt.unwrap_or_default()));
        }
        // The task is this invocation's prompt: a resumed checkpoint's history can end with a
        // summary or a nudge, which are user messages too. Without a prompt it is the last user
        // message of the history the run was given.
        let task_prompt = if user_prompt.is_empty() {
            crate::compaction::last_user_message(&history)
                .map(|index| history[index].content.clone())
                .unwrap_or_default()
        } else {
            user_prompt.clone()
        };
        if !user_prompt.is_empty() {
            history.push(ChatMessage::with_parts("user", user_prompt));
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
        // A run resumed after an approval counts on from what the paused run had used.
        if let Some(spent) = &self.config.spent {
            next_turn = usize::try_from(spent.turns).unwrap_or(usize::MAX);
            total_tool_calls = usize::try_from(spent.tool_calls).unwrap_or(usize::MAX);
            accumulated_duration_ms = spent.duration_ms;
            ledger.run.restore(UsageTotals {
                prompt_tokens: spent.prompt_tokens,
                completion_tokens: spent.completion_tokens,
                reasoning_tokens: spent.reasoning_tokens,
                cost_usd: spent.cost_usd,
                cost_estimate_complete: spent.cost_estimate_complete,
                guessed_price: false,
            });
        }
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
                let mut state = RunnerCheckpointStateV1 {
                    version: 1,
                    sequence: 0,
                    identity_sha256: request.identity_sha256.clone(),
                    trace_id: trace_id.clone(),
                    history: history.clone(),
                    source_data: source_data.clone(),
                    next_turn,
                    total_tool_calls,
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
                    accumulated_duration_ms,
                    completed_result: None,
                };
                ledger.save_to(&mut state);
                (None, state)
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
                object_arguments(&mut history);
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
                if let Some(mut result) = state.completed_result.clone() {
                    object_arguments(&mut result.history);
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
                // A run that ended has its result (above). A run whose cost cap could not be enforced (a call without a price, its own or
                // a subagent's) failed with that error; its saved totals say so, and a resume
                // fails the same way instead of going on with the cap unenforced.
                if !state.cost_estimate_complete && self.config.max_cost_usd.is_some() {
                    return Err(CoreRunnerError::ModelUsage(ModelUsageError::UnpricedCall {
                        model: None,
                    }));
                }
                // A checkpoint the host reconciled can end in calls the process never finished: they
                // get the result a cancelled call gets. Anything else out of shape is refused.
                crate::history_shape::answer_open_calls(&mut history);
                crate::history_shape::check_tool_pairing(&history).map_err(|error| {
                    CoreRunnerError::InvalidHistory(format!(
                        "the checkpoint's history breaks the tool-call pairing: {error}"
                    ))
                })?;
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
        if let Some(meter) = &self.config.meter {
            meter.window_known(resolved_window);
        }
        let mut warnings: Vec<Warning> = Vec::new();
        // A store whose files others can read still opens: the run says so.
        for warning in self.config.wal_logger.iter().flat_map(|l| l.warnings()) {
            emit_warning(&mut on_event, &mut warnings, warning.clone());
        }
        // What mounting the run's tools had to say (a tool read-only mode left out).
        for warning in &self.config.startup_warnings {
            emit_warning(&mut on_event, &mut warnings, warning.clone());
        }
        let mut stuck_guard = StuckGuard::with_threshold(self.config.circuit_breaker_threshold);
        let mut reply_state = ReplyState::new();
        let mut finish_gate_used = false;
        let mut stop_reason = StopReason::MaxTurns;
        let mut summarizer = ModelSummarizer::new(self.model.clone());
        let mut started_window = false;
        let mut tools_bytes = 0_i64;
        // A run that stops before its last turn (a cancel, a reply over the length limit) ends
        // like any other: its result is the checkpoint's completed result, so a resume returns
        // it and runs nothing again.
        macro_rules! stop_result {
            ($reason:expr) => {{
                // Every early exit (a cancel in any phase) passes here: a call of the last reply
                // that did not finish gets its result now.
                seal_history(&mut history);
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
                    verification: verification_report(&self.config, &final_content, budget_exit, &mut on_event, &mut warnings).await,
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
        // What the run has used by now, `$turns` turns taken.
        macro_rules! spent {
            ($turns:expr) => {{
                let usage = ledger.totals();
                ish_data_plane::approvals::RunSpent {
                    turns: $turns,
                    tool_calls: total_tool_calls as u64,
                    prompt_tokens: usage.prompt_tokens,
                    completion_tokens: usage.completion_tokens,
                    reasoning_tokens: usage.reasoning_tokens,
                    cost_usd: usage.cost_usd,
                    cost_estimate_complete: usage.cost_estimate_complete,
                    duration_ms: accumulated_duration_ms + start.elapsed().as_secs_f64() * 1000.0,
                    // A run without a turn cap records none.
                    max_turns: (self.config.max_turns != usize::MAX)
                        .then_some(self.config.max_turns as u64),
                    max_total_tokens: self.config.max_total_tokens.map(|cap| cap as u64),
                    max_cost_usd: self.config.max_cost_usd,
                }
            }};
        }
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
            // Work whose policy has ended (a job of a session that closed) asks the model nothing more.
            if let Some(why) = crate::access::ended() {
                return Err(CoreRunnerError::Other(why));
            }
            // What the last turn's tools spent (a subagent, a background job) counts against the
            // guardrails before the next request: the run stops as it would after its own reply.
            if ledger.exceeded().is_some() {
                // The last step is done, whatever the budget makes of the run.
                let spent = spent!(turn as u64);
                self.safe_point(&mut history, spent, false, false).await;
            }
            budget_check!('turns);
            // The last allowed turn tells the model to stop using tools and
            // summarise its work; no tool is run from its reply.
            let final_turn = self.config.max_turns != usize::MAX
                && self.config.max_turns >= 2
                && turn + 1 == self.config.max_turns;
            // Every call of the last step has its result here.
            let spent = spent!(turn as u64);
            if self
                .safe_point(&mut history, spent, !final_turn, false)
                .await
                == crate::steering::AfterPoint::Rebuild
            {
                stop_result!(StopReason::Cancelled);
            }
            if !started_window {
                started_window = true;
                window.set_tools_bytes(tools_bytes);
                for warning in window.start(&history, &task_prompt) {
                    emit_warning(&mut on_event, &mut warnings, warning);
                }
            }
            // Compaction on the window trigger: the history is replaced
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
                self.history_rewritten();
                if let Some((key, serialized)) = archive {
                    keep_context_archive(&archives, &mut source_data, key, serialized);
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
                .filter(|tool| tool.exposed_to_model() && crate::access::offered(tool))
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
            sort_schemas(&mut tool_schemas);
            tools_bytes = serde_json::to_string(&tool_schemas).map_or(0, |s| s.len() as i64);
            summarizer.tools.clone_from(&tool_schemas);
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
                    .map_err(CoreRunnerError::LifecycleHook)?;
                if let Some(messages) = context.input_payload.as_ref().and_then(|value| {
                    serde_json::from_value::<Vec<ChatMessage>>(value.clone()).ok()
                }) {
                    let mut messages = messages;
                    object_arguments(&mut messages);
                    crate::history_shape::check_tool_pairing(&messages).map_err(|error| {
                        CoreRunnerError::InvalidHistory(format!(
                            "the history a before-model hook returned breaks the tool-call pairing: {error}"
                        ))
                    })?;
                    if messages != history {
                        window.history_replaced(&history, &messages);
                        history = messages;
                        self.history_rewritten();
                    }
                }
            }
            let buffer_guarded_tokens = !self.config.guardrails.output.is_empty();
            let mut guarded_tokens: Vec<(u32, String)> = Vec::new();
            let mut overflow_recoveries = 0usize;
            let mut guard_iterations = 0usize;
            let model_result = loop {
                guard_iterations += 1;
                if guard_iterations > 64 {
                    return Err(window.overflow(
                        &history,
                        "the request still does not fit the context window after compaction",
                    ));
                }
                // A.4: the reply limit of this request, from the window and the
                // current count. When the room is too small, compact first.
                if self.config.compaction {
                    match window.reply_limit(&history) {
                        ReplyLimitDecision::CompactFirst => {
                            if !window.has_compactable(&history) {
                                return Err(window.overflow(
                                    &history,
                                    "the system prompt, tools and task leave no room for a reply and there is nothing to compact",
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
                            self.history_rewritten();
                            if let Some((key, serialized)) = archive {
                                keep_context_archive(&archives, &mut source_data, key, serialized);
                            }
                            // The summary calls count before the next request.
                            budget_check!('turns);
                            continue;
                        }
                        ReplyLimitDecision::DropRecentTurns => {
                            if !window.drop_oldest_kept_turn(&mut history) {
                                return Err(window.overflow(
                                    &history,
                                    "no room is left for a reply after compaction, even with no recent turns kept",
                                ));
                            }
                            self.history_rewritten();
                            // Each drop makes the history shorter, so it ends by itself.
                            guard_iterations -= 1;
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
                let options =
                    crate::model_adapter::turn_options(&window.request_values(&request_history));
                let mut open_call = crate::model_adapter::OpenCall::default();
                let result = {
                    let lifecycle_observer = self.config.lifecycle_observer.clone();
                    let lifecycle_context = model_lifecycle.clone();
                    let mut callback = on_event.as_deref_mut();
                    let open_call = &mut open_call;
                    let mut handle = |event: crate::models::ModelEvent| {
                        open_call.note(&event);
                        match event {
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
                                usage: _,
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
                        }
                    };
                    debug_assert_eq!(
                        crate::history_shape::check_tool_pairing(&request_history),
                        Ok(()),
                        "a request must never carry a history a provider refuses"
                    );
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
                    self.record_dropped_call(&ledger, &open_call, &mut on_event)?;
                    cancelled_result!();
                };
                // A call that failed after billed attempts (retries, broken streams) was billed
                // for them: they count, whatever happens next (a compaction and a new request,
                // a stop, an error).
                if let Err(error) = &result {
                    // Whether the provider prices this model's replies: then, with no run rates,
                    // an attempt's price is unknown rather than zero.
                    let provider_priced = self.provider_prices_calls();
                    let mut pricing_error = None;
                    for attempt in error.failed_attempts() {
                        let (data, recorded) =
                            self.record_failed_attempt(&ledger, attempt, provider_priced, None);
                        emit_usage(&mut on_event, data);
                        if let Err(error) = recorded {
                            pricing_error.get_or_insert(error);
                        }
                    }
                    if let Some(error) = pricing_error {
                        return Err(error);
                    }
                    // The model can fail in the same poll in which the run was cancelled: the
                    // select above saw no cancel yet.
                    if is_cancelled(cancellation.as_ref()) {
                        cancelled_result!();
                    }
                    // They count before the request is sent again.
                    budget_check!('turns);
                }
                // Recovery. A context overflow: compact and retry once;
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
                                return Err(window.overflow(
                                    &history,
                                    "no room is left for a reply after compaction, even with no recent turns kept",
                                ));
                            }
                            self.history_rewritten();
                        } else {
                            if !window.has_compactable(&history) {
                                return Err(window.overflow(
                                    &history,
                                    &format!("the system prompt, tools and task leave no room for a reply and there is nothing to compact: {error}"),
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
                            self.history_rewritten();
                            if let Some((key, serialized)) = archive {
                                keep_context_archive(&archives, &mut source_data, key, serialized);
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
                            return Err(window.overflow(
                                &history,
                                &format!("the request does not fit the context window after compaction: {error}"),
                            ));
                        }
                        // The first request holds only the mandatory part: a summary of it
                        // would remove nothing, so the run ends here, with no summary call.
                        if !window.has_compactable(&history) {
                            return Err(window.overflow(
                                &history,
                                &format!("the system prompt, tools and task do not fit the context window and there is nothing to compact: {error}"),
                            ));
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
                        self.history_rewritten();
                        if let Some((key, serialized)) = archive {
                            keep_context_archive(&archives, &mut source_data, key, serialized);
                        }
                        // The summary calls count before the next request.
                        budget_check!('turns);
                        overflow_recoveries += 1;
                        continue;
                    }
                    if kind == FailureKind::ContextOverflow || kind == FailureKind::RoomTooSmall {
                        return Err(window.overflow(&history, &error.to_string()));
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
            // Every billed part of the call is recorded before any error of it is returned: a
            // failed attempt without a price does not drop the tokens of the reply that succeeded.
            // The billed attempts of this call that failed: their `usage` events come with the
            // reply's own.
            let mut attempt_usages = Vec::new();
            let mut pricing_error = None;
            for attempt in &reply.failed_attempts {
                let (data, recorded) = self.record_failed_attempt(
                    &ledger,
                    attempt,
                    reply.response.estimated_cost_usd.is_some(),
                    reply.response.model.as_deref(),
                );
                attempt_usages.push(data);
                if let Err(error) = recorded {
                    pricing_error.get_or_insert(error);
                }
            }
            for warning in &reply.warnings {
                if REPLY_ONCE_A_RUN.contains(&warning.code.as_str())
                    && warnings.iter().any(|w| w.code == warning.code)
                {
                    continue;
                }
                emit_warning(
                    &mut on_event,
                    &mut warnings,
                    Warning::new(warning.code.clone(), warning.message.clone()),
                );
            }
            let mut resp = reply.response;
            // Token counters come from remote provider responses. Saturate on
            // malformed/extreme values so accounting cannot panic in debug
            // builds or wrap and bypass configured budgets in release builds.
            // Recorded before the lifecycle hook, whose error would otherwise drop them (the
            // usage is the provider's measurement, which a hook cannot change).
            let recorded = self.record_call(&mut ledger, crate::model_adapter::usage_of(&resp));
            if let Some(error) = pricing_error {
                return Err(error);
            }
            let priced_usage = recorded?;
            // A run cancelled while the reply came in ends as cancelled, as it does when the select
            // above sees the cancel first; the reply was billed, so its usage counts.
            // Nor is the reply acted on when the run's work ended meanwhile.
            let cancelled = is_cancelled(cancellation.as_ref());
            let ended = crate::access::ended().filter(|_| !cancelled);
            if cancelled || ended.is_some() {
                attempt_usages.push(usage_data(&ModelUsage {
                    prompt_tokens: resp.prompt_tokens,
                    completion_tokens: resp.completion_tokens,
                    cached_prompt_tokens: resp.cached_prompt_tokens,
                    ..priced_usage
                }));
                for data in attempt_usages {
                    emit_usage(&mut on_event, data);
                }
                if let Some(why) = ended {
                    return Err(CoreRunnerError::Other(why));
                }
                cancelled_result!();
            }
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
                    .map_err(CoreRunnerError::LifecycleHook)?;
                if let Some(output) = context.output_payload.clone() {
                    let replacement: crate::types::ModelResponse = serde_json::from_value(output)
                        .map_err(|error| {
                        CoreRunnerError::LifecycleHook(format!(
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
            if let Some(meter) = &self.config.meter {
                meter.replied(resp.prompt_tokens, resp.completion_tokens);
            }
            if let Some(warning) = window.observe(&history, resp.prompt_tokens) {
                emit_warning(&mut on_event, &mut warnings, warning);
            }
            // The call's `usage` event comes after all of its chunks (buffered ones included): it
            // ends the call in the event stream (see `ChunkAttempts`).
            attempt_usages.push(usage_data(&ModelUsage {
                prompt_tokens: resp.prompt_tokens,
                completion_tokens: resp.completion_tokens,
                cached_prompt_tokens: resp.cached_prompt_tokens,
                ..priced_usage.clone()
            }));
            // The guardrails bound what the run spends in total (its subagents and summary calls
            // included), and an enclosing run's guardrails bound it too.
            if let Some(error) = ledger.take_pricing_error() {
                return Err(CoreRunnerError::ModelUsage(error));
            }
            if let Some(trip) = ledger.exceeded() {
                if trip.on_exceeded == "raise" {
                    for data in attempt_usages.drain(..) {
                        emit_usage(&mut on_event, data);
                    }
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
                    for data in attempt_usages.drain(..) {
                        emit_usage(&mut on_event, data);
                    }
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
            for data in attempt_usages.drain(..) {
                emit_usage(&mut on_event, data);
            }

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
            } else if !budget_exit {
                // (A reply that crossed the budget in `summarize_and_exit` mode ends the run
                // with the budget note, whatever its finish reason: no nudge, no more requests.)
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
                    ReplyDecision::Nudge {
                        assistant,
                        mut user,
                    } => {
                        // A call written as text that did not parse is a rejected call too.
                        if let Some(problem) = facts.text_call_problem.as_ref().filter(|problem| {
                            self.config.enable_circuit_breaker && user.text() == **problem
                        }) {
                            let mut answer = problem.clone();
                            let written = serde_json::json!(facts.content);
                            stuck_guard.answer(TEXT_CALL, &written, &mut answer);
                            user = ChatMessage::user(answer);
                        }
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
                                return Err(CoreRunnerError::StructuredOutput(format!(
                                    "response did not match the requested schema after {} repair attempt(s): {}",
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
                            // What could not be checked is not said to be missing; the result's check reports it.
                            let missing = barrier.find_missing().await.unwrap_or_default();
                            if !missing.is_empty()
                                && barrier_retries < barrier.max_retries
                                && turn < self.config.max_turns - 1
                            {
                                barrier_retries += 1;
                                let barrier_msg =
                                    ArtifactBarrierConfig::format_barrier_prompt(&missing);
                                history.push(crate::replies::assistant_message(
                                    &reasoning_parts,
                                    resp.content.as_deref().unwrap_or_default(),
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
                    history.push(crate::replies::assistant_message(
                        &reasoning_parts,
                        resp.content.as_deref().unwrap_or_default(),
                    ));
                    history.push(ChatMessage::user(crate::replies::FINISH_GATE_PROMPT));
                    continue;
                }
                final_content = resp.content.unwrap_or_default();
                history.push(crate::replies::assistant_message(
                    &reasoning_parts,
                    &final_content,
                ));
                // The user said something while the answer was written: the run goes on with it.
                if !budget_exit && turn + 1 < self.config.max_turns {
                    let spent = spent!(turn as u64 + 1);
                    if self.safe_point(&mut history, spent, true, true).await
                        != crate::steering::AfterPoint::Same
                    {
                        continue;
                    }
                }
                stop_reason = if final_turn {
                    StopReason::MaxTurns
                } else {
                    StopReason::EndTurn
                };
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
                            &mut on_event,
                            &mut warnings,
                        )
                        .await,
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

            if let Some(points) = &self.config.safe_points {
                points.calling(&mut history);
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

            let step_calls = resp.tool_calls.len();
            let mut sequential_tool_calls = resp.tool_calls;
            let mut executed_in_parallel = false;
            if let Some(prepared) = self.prepare_batch(&sequential_tool_calls)? {
                let batch_end = self
                    .execute_batch(
                        prepared,
                        crate::runner::batch::BatchContext {
                            history: &mut history,
                            source_data: &mut source_data,
                            total_tool_calls: &mut total_tool_calls,
                            warnings: &mut warnings,
                            on_event: &mut on_event,
                            cancellation: cancellation.as_ref(),
                            archives: &archives,
                            stuck: self
                                .config
                                .enable_circuit_breaker
                                .then_some(&mut stuck_guard),
                            trace_id: &trace_id,
                            run_span_id: &run_span_id,
                        },
                    )
                    .await?;
                if matches!(batch_end, crate::runner::batch::BatchEnd::Cancelled) {
                    cancelled_result!();
                }
                sequential_tool_calls.clear();
                executed_in_parallel = true;
            }
            let single_direct_tool_call = !executed_in_parallel && sequential_tool_calls.len() == 1;
            let mut direct_result: Option<String> = None;
            for tc in sequential_tool_calls {
                // No call starts once the run is cancelled; the calls left get their result when
                // the cancelled result is built.
                if cancellation
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled)
                {
                    cancelled_result!();
                }
                total_tool_calls += 1;
                // Unknown tools, malformed arguments and bad arguments are
                // answered in the call's tool result; argument-name
                // variants are rewritten to the schema's own names.
                let tc = match self.precheck_call(&tc) {
                    crate::runner::batch::Precheck::Reject { by, mut message } => {
                        if let Some(callback) = on_event.as_deref_mut() {
                            crate::runner::batch::emit_start(callback, &tc, &tc.arguments);
                            crate::runner::batch::emit_refused_end(callback, &tc, by, &message);
                        }
                        if self.config.enable_circuit_breaker {
                            stuck_guard.answer(&tc.name, &tc.arguments, &mut message);
                        }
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
                let call_scope = crate::subagents::CallScope::among(tc.id.clone(), step_calls)
                    .with_masker(self.config.secret_masker.clone());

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
                        Some(t) if crate::access::offered(t) => {
                            (t.name().to_string(), Some(t.clone()))
                        }
                        None => {
                            let found = self.tools.iter().find(|(k, tool)| {
                                k.eq_ignore_ascii_case(&tc.name) && crate::access::offered(tool)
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
                        let mut message = crate::tool_args::unknown_tool_message(
                            &tc.name,
                            &self.model_tool_names(),
                        );
                        if let Some(callback) = on_event.as_deref_mut() {
                            crate::runner::batch::emit_start(callback, &tc, &tc.arguments);
                            crate::runner::batch::emit_refused_end(
                                callback,
                                &tc,
                                ish_data_plane::events::RefusedBy::UnknownTool,
                                &message,
                            );
                        }
                        if self.config.enable_circuit_breaker {
                            stuck_guard.answer(&tc.name, &tc.arguments, &mut message);
                        }
                        history.push(ChatMessage::tool(message, tc.id, Some(tc.name)));
                        continue;
                    }
                };

                // The archive reader is no registered tool, so the check above left its call as it was.
                if !tc.arguments.is_object() {
                    let mut message = crate::runner::batch::not_an_object_message(
                        &tc,
                        target_tool_instance.schema_json().as_ref(),
                    );
                    if let Some(callback) = on_event.as_deref_mut() {
                        crate::runner::batch::emit_start(callback, &tc, &tc.arguments);
                        crate::runner::batch::emit_refused_end(
                            callback,
                            &tc,
                            ish_data_plane::events::RefusedBy::InvalidArguments,
                            &message,
                        );
                    }
                    if self.config.enable_circuit_breaker {
                        stuck_guard.answer(&tc.name, &tc.arguments, &mut message);
                    }
                    history.push(ChatMessage::tool(message, tc.id, Some(tc.name)));
                    continue;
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

                let register_scope_matches = self.register_scope_matches(&tc.arguments);
                let empty_registers = HashMap::new();
                let (register_source, register_inherited) = if register_scope_matches {
                    (&source_data, &inherited_source_data)
                } else {
                    (&empty_registers, &empty_registers)
                };
                let mut tool_call_arguments = tc.arguments.clone();
                let ask_policy = self.config.sanitize_literal_arguments
                    && target_tool_instance
                        .before_policy(&tc.id, &tool_call_arguments)
                        .await;
                if ask_policy {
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
                        tool_call_arguments = sanitized.map_err(|error| {
                            crate::runner::batch::refused_by_policy(
                                &mut on_event,
                                self.config.secret_masker.as_ref(),
                                &tc,
                                error,
                            )
                        })?;
                    } else if let Some(control) = self.config.data_plane_access_control.as_deref() {
                        tool_call_arguments = sanitize_literal_tool_arguments(
                            &tool_call_arguments,
                            control,
                            &self.config.agent_name,
                            &canonical_target_tool,
                        )
                        .map_err(|error| {
                            crate::runner::batch::refused_by_policy(
                                &mut on_event,
                                self.config.secret_masker.as_ref(),
                                &tc,
                                error,
                            )
                        })?;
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
                            .map_err(CoreRunnerError::DataPlane)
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
                        .map_err(CoreRunnerError::DataPlane)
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
                        .map_err(CoreRunnerError::LifecycleHook)?;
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

                // The arguments as the model wrote them, after the hook and before any secret is put
                // in: what an approval pause stores, returns and is matched against.
                let written_args = self.config.secret_masker.is_some().then(|| args.clone());
                // the placeholders of an earlier process, each with this one's for the same secret
                let mut taken_over = std::collections::BTreeMap::new();

                // A call that needs approval may hold the placeholders of an earlier process, whose
                // stored pause says which secrets they stand for.
                if let (Some(masker), Some(logger)) =
                    (&self.config.secret_masker, &self.config.wal_logger)
                {
                    if target_tool_instance.requires_approval() == Ok(true)
                        && !secret_tokens_in(&args).is_empty()
                    {
                        let (masker, logger) = (masker.clone(), logger.clone());
                        let (tool, written) = (canonical_target_tool.clone(), args.clone());
                        let taken = run_sqlite_blocking("read approval snapshot", move || {
                            let stored = crate::approval_resume::stored_secret_verifiers(
                                &logger, &masker, &tool, &written,
                            )?;
                            Ok(masker.take_over(&written, &stored))
                        })
                        .await
                        .map_err(|error| {
                            CoreRunnerError::Checkpoint(RunnerCheckpointError::Execution(error))
                        })?;
                        (args, taken_over) = taken.map_err(|token| {
                            CoreRunnerError::SecurityPolicyViolation(Box::new(
                                SecurityPolicyViolationDetails {
                                    target_tool: canonical_target_tool.clone(),
                                    argument_path: String::new(),
                                    error: secret_not_available(&token, &canonical_target_tool),
                                    marker: Some(token),
                                },
                            ))
                        })?;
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
                            if ask_policy {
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
                                    args = sanitized.map_err(|error| {
                                        crate::runner::batch::refused_by_policy(
                                            &mut on_event,
                                            self.config.secret_masker.as_ref(),
                                            &tc,
                                            error,
                                        )
                                    })?;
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
                                    .map_err(|error| {
                                        crate::runner::batch::refused_by_policy(
                                            &mut on_event,
                                            self.config.secret_masker.as_ref(),
                                            &tc,
                                            error,
                                        )
                                    })?;
                                }
                            }
                        }
                        Err(mut failure) => {
                            // a call that needs approval may have been written by an earlier process
                            if let SecurityPolicyError::UnissuedToken(token) =
                                failure.error.as_ref()
                            {
                                if target_tool_instance.requires_approval() == Ok(true) {
                                    *failure.error =
                                        secret_not_available(token, &canonical_target_tool);
                                }
                            }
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

                let kept_args = written_args.as_ref().unwrap_or(&args);
                if target_tool_instance
                    .requires_approval()
                    .map_err(CoreRunnerError::ToolExecution)?
                    && !target_tool_instance.approval_granted_for(kept_args)
                {
                    let snapshot_id = format!("snap_{}", uuid::Uuid::new_v4().simple());
                    let spent = spent!(turn as u64 + 1);
                    // Persist the pause so a host can load it by id and resume it.
                    if let Some(logger) = self.config.wal_logger.clone() {
                        let snapshot_id = snapshot_id.clone();
                        let trace_id = trace_id.clone();
                        let history = history.clone();
                        let action = ToolCall {
                            id: tc.id.clone(),
                            name: canonical_target_tool.to_string(),
                            arguments: kept_args.clone(),
                        };
                        let source_data = serde_json::to_value(&source_data)
                            .unwrap_or_else(|_| serde_json::json!({}));
                        let inherited = serde_json::to_value(&inherited_source_data)
                            .unwrap_or_else(|_| serde_json::json!({}));
                        let spent = spent.clone();
                        let files = self.config.files.clone();
                        let masker = self.config.secret_masker.clone();
                        let taken_over = taken_over.clone();
                        run_sqlite_blocking("persist approval snapshot", move || {
                            let verifiers = masker.as_ref().and_then(|masker| {
                                masker.verifiers_for(&action.arguments, &taken_over)
                            });
                            crate::approval_resume::persist_approval_pause(
                                &files,
                                &logger,
                                &snapshot_id,
                                &trace_id,
                                history,
                                action,
                                source_data,
                                inherited,
                                Some(spent),
                                verifiers,
                            )
                        })
                        .await
                        .map_err(|error| {
                            CoreRunnerError::Checkpoint(RunnerCheckpointError::Execution(error))
                        })?;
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
                                "arguments": kept_args,
                                "id": tc.id
                            }),
                            paused_state: serde_json::json!({
                                "history": history,
                                "source_data": source_data,
                                "inherited_source_data": inherited_source_data,
                                "spent": spent,
                            }),
                        }));
                    return Err(error);
                }

                if let Some(callback) = on_event.as_deref_mut() {
                    callback(crate::types::StreamEvent {
                        event_type: "tool_start".to_string(),
                        data: serde_json::json!({"name": tc.name, "arguments": tc.arguments, "id": tc.id}),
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
                        let child_res = match crate::subagents::CURRENT_CALL
                            .scope(
                                call_scope.clone(),
                                call_tool_with_cancellation(
                                    target_tool_instance.clone(),
                                    child_args,
                                    Some(&source_data),
                                    cancellation.as_ref(),
                                    Some(&trace_id),
                                    Some(&run_span_id),
                                ),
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
                                return Err(CoreRunnerError::fatal_tool(err));
                            }
                            Err(
                                ToolCallError::Recoverable(err)
                                | ToolCallError::RecoverableObservation(err)
                                | ToolCallError::NotStarted(err),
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
                                crate::runner::batch::call_tool_parts_live(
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
                                let limits = self.model.resolved_limits();
                                let (text, images) = crate::runner::batch::split_tool_parts(
                                    output.parts,
                                    &ish_models::images::ImagePolicy::new(
                                        limits.images,
                                        limits.image_limits,
                                    ),
                                    &tc.arguments,
                                );
                                image_parts = images;
                                text
                            }),
                            ToolPartsCompletion::Cancelled { started } => {
                                if started {
                                    let _ = target_tool_instance.finish_tool_output(false).await;
                                }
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
                            return Err(CoreRunnerError::fatal_tool(err));
                        }
                        Err(ToolCallError::Recoverable(err) | ToolCallError::NotStarted(err)) => {
                            raw_output.failed = true;
                            if let (Some(observer), Some(context)) = (
                                self.config.lifecycle_observer.as_ref(),
                                tool_lifecycle.as_mut(),
                            ) {
                                context.complete(None, Some(&err));
                                let told = observer
                                    .dispatch(
                                        crate::interceptors::LifecycleEvent::ToolError,
                                        context,
                                        None,
                                    )
                                    .await;
                                if let Err(error) = told {
                                    discard_output(&target_tool_instance, adapter_invocations)
                                        .await;
                                    return Err(CoreRunnerError::LifecycleHook(error));
                                }
                            }
                            self.log_tool_failure(&trace_id, &tc.name).await;
                            format!("Error executing tool '{}': {}", tc.name, err)
                        }
                        Err(ToolCallError::RecoverableObservation(observation)) => {
                            raw_output.failed = true;
                            if let (Some(observer), Some(context)) = (
                                self.config.lifecycle_observer.as_ref(),
                                tool_lifecycle.as_mut(),
                            ) {
                                context.complete(None, Some(&observation));
                                let told = observer
                                    .dispatch(
                                        crate::interceptors::LifecycleEvent::ToolError,
                                        context,
                                        None,
                                    )
                                    .await;
                                if let Err(error) = told {
                                    discard_output(&target_tool_instance, adapter_invocations)
                                        .await;
                                    return Err(CoreRunnerError::LifecycleHook(error));
                                }
                            }
                            self.log_tool_failure(&trace_id, &tc.name).await;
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
                    let told = observer
                        .dispatch(
                            crate::interceptors::LifecycleEvent::AfterTool,
                            context,
                            None,
                        )
                        .await;
                    if let Err(error) = told {
                        discard_output(&target_tool_instance, adapter_invocations).await;
                        return Err(CoreRunnerError::LifecycleHook(error));
                    }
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
                        return Err(CoreRunnerError::fatal_tool(error));
                    }
                }

                // Publish only after all output guardrails and staged tool
                // acceptance hooks have succeeded. Keep the raw masked result
                // in ContextStore before any observation virtualization.
                self.publish_tool_result(&tc.name, &masked_obs)?;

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

                let whole = masked_obs.clone();
                let mut final_obs = self.cap_tool_result(
                    target_tool_instance.as_ref(),
                    &tc.name,
                    masked_obs,
                    &archives,
                    &mut source_data,
                );
                if self.config.enable_circuit_breaker {
                    stuck_guard.answer_cut(
                        &canonical_target_tool,
                        &fingerprint_args,
                        &whole,
                        &mut final_obs,
                    );
                }

                if let Some(callback) = on_event.as_deref_mut() {
                    for event in call_scope.subagent_events() {
                        callback(event);
                    }
                }
                if on_event.is_some() {
                    let data = self
                        .tool_end_data(&canonical_target_tool, &final_obs, &tc.id, &raw_output)
                        .await;
                    if let Some(callback) = on_event.as_deref_mut() {
                        callback(crate::types::StreamEvent {
                            event_type: "tool_end".to_string(),
                            data,
                            ..Default::default()
                        });
                    }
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
            // A call that finished through a cancel was recorded above; the run ends cancelled
            // now, before anything else is sent or ended normally.
            if cancellation
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            {
                cancelled_result!();
            }
            if direct_result.is_some() {
                // The turn's tools spent (a subagent) before the run ends on their answer.
                budget_check!('turns);
            }
            if let Some(content) = direct_result {
                stop_reason = StopReason::EndTurn;
                final_content = content;
                // The tool's answer stands: no message of the user is taken here any more.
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
                            &mut on_event,
                            &mut warnings,
                        )
                        .await,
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
        seal_history(&mut history);
        let duration_ms = accumulated_duration_ms + start.elapsed().as_secs_f64() * 1000.0;
        let verification = verification_report(
            &self.config,
            &final_content,
            budget_exit,
            &mut on_event,
            &mut warnings,
        )
        .await;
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

/// Tool definitions in the order every request sends them in: by name.
fn sort_schemas(schemas: &mut [serde_json::Value]) {
    fn name(schema: &serde_json::Value) -> Option<&str> {
        schema.pointer("/function/name")?.as_str()
    }
    schemas.sort_by(|a, b| name(a).cmp(&name(b)));
}

/// Keep a compaction's archive where the reader tool finds it: in this run's source data, and in
/// the store later runs of the conversation start from.
fn keep_context_archive(
    archives: &ArchiveStore,
    source_data: &mut HashMap<String, String>,
    key: String,
    archive: String,
) {
    archives.lock().insert(key.clone(), archive.clone());
    source_data.insert(key, archive);
}

/// Whether `message` can name an archive: a compaction's summary, or a tool result that was cut.
fn names_archives(message: &ChatMessage) -> bool {
    message.role == "tool" || crate::compaction::is_compaction_message(message)
}

/// The key of an archive's stored record: a session reads only its own archives, whatever a tool
/// result says.
fn archive_record_key(session_id: &str, key: &str) -> String {
    format!("{session_id}/{key}")
}

/// The archives the summaries and the cut tool results in `history` name, and the ones those archives name in turn.
fn load_session_archives(
    logger: &SqliteWalLogger,
    session_id: &str,
    history: &[ChatMessage],
) -> Result<std::collections::BTreeMap<String, String>, String> {
    let keys_in = |text: &str| -> Vec<String> {
        text.match_indices(crate::context_archive::CONTEXT_ARCHIVE_KEY_PREFIX)
            .filter_map(|(start, prefix)| text.get(start..start + prefix.len() + 64))
            .filter(|key| crate::context_archive::is_context_archive_key(key))
            .map(str::to_string)
            .collect()
    };
    let mut wanted: Vec<String> = history
        .iter()
        .filter(|message| names_archives(message))
        .flat_map(|message| keys_in(&message.text()))
        .collect();
    let mut found = std::collections::BTreeMap::new();
    while let Some(key) = wanted.pop() {
        if found.contains_key(&key) {
            continue;
        }
        let record = logger
            .get_app_record(ARCHIVE_COLLECTION, &archive_record_key(session_id, &key))
            .map_err(|error| format!("SessionHistoryError: {error}"))?;
        if let Some(archive) = record
            .as_ref()
            .and_then(|record| record["archive"].as_str())
        {
            wanted.extend(keys_in(archive));
            found.insert(key, archive.to_string());
        }
    }
    Ok(found)
}

/// Make the history a run returns or stores well-formed: every call of the last reply gets its
/// result ([`crate::history_shape::answer_open_calls`]). The two places a result is built (an early
/// exit and the normal end) both call it.
fn seal_history(history: &mut Vec<ChatMessage>) {
    crate::history_shape::answer_open_calls(history);
    debug_assert_eq!(
        crate::history_shape::check_tool_pairing(history),
        Ok(()),
        "a run must never return or store a history a provider refuses"
    );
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

/// A compaction asked for between runs.
#[derive(Debug, Clone, Default)]
pub struct CompactRequest {
    /// The system prompt of the conversation's runs, put in front of a history that has none.
    pub system_prompt: Option<String>,
    pub history: Vec<ChatMessage>,
    /// What the user wants of the summary.
    pub instructions: Option<String>,
    /// What the provider counted for the history: the prompt of its last request and the reply.
    pub reported_tokens: Option<u64>,
}

/// What a compaction asked for did.
#[derive(Debug, Clone, Default)]
pub struct CompactReport {
    /// False when the conversation is too short for a summary to make it shorter: no model was
    /// called and the history is as it was.
    pub compacted: bool,
    pub messages_before: usize,
    pub messages_after: usize,
    pub removed_messages: usize,
    pub kept_messages: usize,
    pub summary_calls: usize,
    /// An estimate, in tokens, of the next request without its prompt, before the compaction and
    /// after it. It starts from the provider's count of the last request when there is one.
    pub context_used_before: u64,
    pub context_used: u64,
    /// What the summary calls used, and cost when all of them have a price.
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cost_usd: Option<f64>,
    pub summary: Option<String>,
    pub history: Vec<ChatMessage>,
    /// The removed messages, under the key the summary names. It is also put in the runner's
    /// `context_archives`, where the next run finds it.
    pub archive: Option<(String, String)>,
    pub warnings: Vec<Warning>,
}

/// The longest instructions a compaction takes, in characters.
pub const MAX_COMPACT_INSTRUCTIONS: usize =
    ish_data_plane::events::limits::COMPACT_INSTRUCTIONS_CHARS;

impl CoreRunner {
    /// Compact a conversation on request, as a run compacts its own (the summary call with the
    /// run's model and tools, the same history afterwards), whatever its size and also where
    /// automatic compaction is off. The summary calls are in the events, as `usage`, before the
    /// `compaction` that ends them.
    ///
    /// The history is replaced only by a usable summary: an error, a cancel included
    /// ([`CoreRunnerError::is_cancelled`]), leaves the conversation as it was.
    pub async fn compact_on_request(
        &self,
        request: CompactRequest,
        on_event: &mut (dyn FnMut(crate::types::StreamEvent) + Send),
        cancellation: Option<&CancellationToken>,
    ) -> Result<CompactReport, CoreRunnerError> {
        let instructions = request.instructions.as_deref().map(str::trim);
        if instructions.is_some_and(|text| text.chars().count() > MAX_COMPACT_INSTRUCTIONS) {
            return Err(CoreRunnerError::Other(format!(
                "the instructions of a compaction have at most {MAX_COMPACT_INSTRUCTIONS} characters"
            )));
        }
        if let Some(text) = instructions {
            self.config
                .guardrails
                .check_typed("input", text)
                .map_err(CoreRunnerError::GuardrailViolation)?;
        }
        let mut history = request.history;
        object_arguments(&mut history);
        let messages_before = history.len();
        let archives = self.config.context_archives.clone().unwrap_or_default();
        #[cfg(test)]
        let mut checked = |event: crate::types::StreamEvent| {
            crate::event_schemas::stream(&event);
            on_event(event)
        };
        #[cfg(test)]
        let on_event: &mut (dyn FnMut(crate::types::StreamEvent) + Send) = &mut checked;
        let mut on_event = Some(on_event);
        let mut warnings = Vec::new();
        let (resolved_window, resolved_reply_limit, limits) =
            crate::model_adapter::resolve_limits(&self.config, &self.model.resolved_limits());
        let mut window = WindowRuntime::with_limits(
            &self.config,
            resolved_window,
            resolved_reply_limit.map(u64::from),
            limits,
        );
        let mut summarizer = ModelSummarizer::new(self.model.clone());
        summarizer.tools = self.schemas_between_runs(!archives.lock().is_empty());
        window.set_tools_bytes(
            serde_json::to_string(&summarizer.tools).map_or(0, |text| text.len() as i64),
        );
        // on a copy: a conversation with nothing to compact goes back as it came
        let mut sealed = history.clone();
        seal_history(&mut sealed);
        if let Some(prompt) = request.system_prompt.filter(|prompt| !prompt.is_empty()) {
            if sealed.first().is_some_and(|first| first.role != "system") {
                sealed.insert(0, ChatMessage::system(prompt));
            }
        }
        let worth_it = window.begin_request(&sealed, request.reported_tokens, instructions);
        let tokens = |window: &WindowRuntime, history: &[ChatMessage]| {
            u64::try_from(window.count(history).tokens).unwrap_or(0)
        };
        let context_used_before = tokens(&window, &sealed);
        if !worth_it {
            return Ok(CompactReport {
                messages_before,
                messages_after: messages_before,
                kept_messages: messages_before,
                context_used_before,
                context_used: context_used_before,
                history,
                ..Default::default()
            });
        }
        let mut ledger = UsageLedger::new(RunUsage::begin(BudgetLimits::of(&self.config), None));
        let mut data = None;
        let outcome = {
            // the numbers of the compaction are those of its event
            let mut watch = |event: crate::types::StreamEvent| {
                if event.event_type == "compaction" {
                    data = Some(event.data.clone());
                }
                if let Some(on_event) = on_event.as_deref_mut() {
                    on_event(event);
                }
            };
            let mut watch: Option<&mut (dyn FnMut(crate::types::StreamEvent) + Send)> =
                Some(&mut watch);
            self.compact_history(
                &mut window,
                &sealed,
                &summarizer,
                None,
                false,
                &mut ledger,
                &mut watch,
                &mut warnings,
                cancellation,
            )
            .await?
        };
        let Some((compacted, archive)) = outcome else {
            return Err(CoreRunnerError::HostHandleAccess(
                crate::HostHandleAccessError::Cancelled,
            ));
        };
        history = compacted;
        if let Some((key, archive)) = &archive {
            archives.lock().insert(key.clone(), archive.clone());
        }
        let data = data.unwrap_or_default();
        let number = |key: &str| data[key].as_u64().unwrap_or(0) as usize;
        let usage = ledger.final_totals();
        Ok(CompactReport {
            compacted: true,
            messages_before,
            messages_after: history.len(),
            removed_messages: number("removed_messages"),
            kept_messages: number("kept_messages"),
            summary_calls: number("summary_calls"),
            context_used_before,
            context_used: tokens(&window, &history),
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            cost_usd: usage.cost_estimate_complete.then_some(usage.cost_usd),
            summary: data["summary"].as_str().map(str::to_string),
            history,
            archive,
            warnings,
        })
    }

    /// The tool definitions the conversation's next run would send.
    fn schemas_between_runs(&self, archives: bool) -> Vec<serde_json::Value> {
        let mut schemas: Vec<serde_json::Value> = self
            .tools
            .values()
            .filter(|tool| tool.exposed_to_model() && tool.available_to_model())
            .filter_map(|tool| tool.openai_schema_json())
            .collect();
        let named = |name: &String| name.eq_ignore_ascii_case(CONTEXT_ARCHIVE_TOOL_NAME);
        if archives && !self.tools.keys().any(named) {
            schemas.push(context_archive_tool_schema());
        }
        sort_schemas(&mut schemas);
        schemas
    }

    /// `text` without what the session hides, from every model, that of a subagent too; in no session, without what
    /// the host of a run with no masker of its own hides.
    pub(crate) fn hide_result(&self, text: String) -> String {
        let redactor = match self.config.secret_masker {
            Some(_) => ish_caps::jobs::session_redactor(),
            None => ish_caps::jobs::outer_redactor(),
        };
        match redactor {
            Some(redactor) => redactor.mask(&text),
            None => text,
        }
    }

    /// A call's result as the model gets it. A result over the tool's limit, or the run's
    /// (`max_tool_result_chars`), is cut and kept whole in the run's archive, which the archive
    /// reader pages through. It is left whole when that reader is not there: its name is taken by
    /// a tool of the caller's.
    pub(crate) fn cap_tool_result(
        &self,
        tool: &dyn ToolBackend,
        name: &str,
        text: String,
        archives: &ArchiveStore,
        source_data: &mut HashMap<String, String>,
    ) -> String {
        use ish_data_plane::tool_backend::ResultLimit;
        // Before the cut, which could divide a secret.
        let text = self.hide_result(text);
        let limit = match tool.result_limit() {
            ResultLimit::Own => return text,
            ResultLimit::Run => self.config.max_tool_result_chars,
            ResultLimit::Chars(limit) => limit,
        };
        let reader_taken = self
            .tools
            .keys()
            .any(|name| name.eq_ignore_ascii_case(CONTEXT_ARCHIVE_TOOL_NAME));
        if reader_taken {
            return text;
        }
        match crate::context_archive::cut_tool_result(name, &text, limit) {
            Some((view, key, archive)) => {
                keep_context_archive(archives, source_data, key, archive);
                view
            }
            None => text,
        }
    }

    /// Record the summary calls of a compaction that finished. Every one was billed, whether the
    /// compaction ends, fails or is cancelled: it is recorded like a call of the loop, with the
    /// same price and checks, and each before the first error among them is returned.
    fn record_summary_calls(
        &self,
        summarizer: &ModelSummarizer,
        finished: SummaryBilling,
        ledger: &mut UsageLedger,
        on_event: &mut Option<&mut (dyn FnMut(crate::types::StreamEvent) + Send)>,
    ) -> Result<(), CoreRunnerError> {
        let mut pricing_error = None;
        for call in summarizer.take_dropped_calls() {
            if let Err(error) = self.record_dropped_call(ledger, &call, on_event) {
                pricing_error.get_or_insert(error);
            }
        }
        for (attempt, provider_priced, model) in &finished.failed_attempts {
            let (data, recorded) =
                self.record_failed_attempt(ledger, attempt, *provider_priced, model.as_deref());
            emit_usage(on_event, data);
            if let Err(error) = recorded {
                pricing_error.get_or_insert(error);
            }
        }
        for usage in finished.usages {
            ledger.run.note_summary_call(ledger.model_usages.len());
            match self.record_call(ledger, usage) {
                Ok(usage) => emit_usage(on_event, usage_data(&usage)),
                Err(error) => {
                    pricing_error.get_or_insert(error);
                }
            }
        }
        pricing_error.map_or(Ok(()), Err)
    }
}

impl CoreRunner {
    /// One compaction: the summary call(s) with the run's own model, the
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
        // What the request held, as the trigger or the failed request counted it. Both `context_used` members are ish's
        // own estimates; a name that ends in `_tokens` is a count the provider reported.
        let context_used_before = failed_count.unwrap_or_else(|| window.count(history).tokens);
        // Only the run of a session says that one begins.
        if let (Some(_), Some(callback)) = (&self.config.meter, on_event.as_deref_mut()) {
            callback(crate::types::StreamEvent {
                event_type: "compaction_started".to_string(),
                data: serde_json::json!({ "context_used_before": context_used_before }),
                ..Default::default()
            });
        }
        let (outcome, finished) = compact_until_cancelled(
            window,
            history.to_vec(),
            summarizer,
            failed_count,
            deterministic_only,
            cancellation,
        )
        .await;
        self.record_summary_calls(summarizer, finished, ledger, on_event)?;
        let Some(outcome) = outcome else {
            return Ok(None);
        };
        let (new_history, outcome, new_warnings) = outcome.map_err(|error| match error {
            CompactionError::ContextOverflow(message) => window.overflow(history, &message),
            CompactionError::Model(error) => CoreRunnerError::ModelFailure(error),
            CompactionError::NoSummary(message) => {
                CoreRunnerError::ModelFailure(crate::models::ModelError::Other(message))
            }
        })?;
        ledger.run.note_compaction();
        if let Some(meter) = &self.config.meter {
            meter.compacted(window.count(&new_history).tokens);
        }
        for warning in new_warnings {
            emit_warning(on_event, warnings, warning);
        }
        if let Some(callback) = on_event.as_deref_mut() {
            let data = serde_json::json!({
                "kind": match outcome.kind {
                    crate::compaction::CompactionKind::Summary => "summary",
                    crate::compaction::CompactionKind::Chunked => "chunked",
                    crate::compaction::CompactionKind::Deterministic => "deterministic",
                },
                "messages_before": before,
                "messages_after": new_history.len(),
                "context_used_before": context_used_before,
                "context_used": window.count(&new_history).tokens,
                "removed_messages": outcome.removed_messages,
                "kept_messages": outcome.kept_messages,
                "summary_calls": outcome.summary_calls,
                "archive_id": outcome.archive.as_ref().map(|(key, _)| key),
                "summary": window
                    .layout
                    .and_then(|layout| new_history.get(layout.task_index + 1))
                    .map(|message| message.text()),
            });
            callback(crate::types::StreamEvent {
                event_type: "compaction".to_string(),
                data,
                ..Default::default()
            });
        }
        Ok(Some((new_history, outcome.archive)))
    }
}

impl CoreRunner {
    /// Whether a call of this run has a price: from the run's rates or from the provider.
    fn prices_calls(&self) -> bool {
        self.config.prompt_cost_per_million_tokens != 0.0
            || self.config.completion_cost_per_million_tokens != 0.0
            || self.provider_prices_calls()
    }

    /// Whether the provider prices this model's replies.
    fn provider_prices_calls(&self) -> bool {
        self.model
            .cost_rate_requirements()
            .iter()
            .any(|requirement| {
                matches!(
                    requirement,
                    crate::models::CostRateRequirement::ProviderSpecific(_)
                )
            })
    }

    /// Records one model call of this run, a reply of the loop or a summary call of a
    /// compaction, the same way: its price (the provider's, else the run's configured rates),
    /// the cost guardrails' checks on that price, and then the totals and `model_usages` together
    /// ([`UsageLedger::record`]). Returns the call as recorded.
    fn record_call(
        &self,
        ledger: &mut UsageLedger,
        mut usage: ModelUsage,
    ) -> Result<ModelUsage, CoreRunnerError> {
        let provider_priced = usage.estimated_cost_usd.is_some();
        match self.price_call(ledger, &usage) {
            Ok((cost, provenance)) => {
                let guessed = self.guesses_price(provider_priced, usage.prompt_tokens, cost);
                usage.total_tokens = usage.prompt_tokens.saturating_add(usage.completion_tokens);
                usage.estimated_cost_usd = cost;
                usage.cost_rate_provenance = provenance;
                ledger
                    .record(usage.clone(), guessed)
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
                    false,
                );
                // The cost is unknown (no price, or an invalid one): each enclosing run with a
                // cost guardrail cannot enforce it and fails with the same error.
                ledger.run.report_pricing_error(&error);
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

    /// Record a call the run dropped before it ended (a cancel): the failed attempts its provider
    /// reported, and an unknown amount for an attempt that was under way.
    fn record_dropped_call(
        &self,
        ledger: &UsageLedger,
        call: &crate::model_adapter::OpenCall,
        on_event: &mut Option<&mut (dyn FnMut(crate::types::StreamEvent) + Send)>,
    ) -> Result<(), CoreRunnerError> {
        if call.attempt_under_way() && self.prices_calls() {
            ledger.add_unlisted(0, 0, 0, None, false);
        }
        let provider_priced = self.provider_prices_calls();
        let mut pricing_error = None;
        for attempt in &call.failed_attempts {
            let (data, recorded) =
                self.record_failed_attempt(ledger, attempt, provider_priced, None);
            emit_usage(on_event, data);
            if let Err(error) = recorded {
                pricing_error.get_or_insert(error);
            }
        }
        pricing_error.map_or(Ok(()), Err)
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
    ) -> (serde_json::Value, Result<(), CoreRunnerError>) {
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
        let data = serde_json::json!({
            "prompt_tokens": attempt.prompt_tokens,
            "completion_tokens": attempt.completion_tokens,
            "cached_tokens": attempt.cached_prompt_tokens,
            "cache_write_tokens": attempt.cache_write_tokens,
            "reasoning_tokens": attempt.reasoning_tokens,
            "cost_usd": priced,
        });
        ledger.add_unlisted(
            attempt.prompt_tokens,
            attempt.completion_tokens,
            attempt.reasoning_tokens,
            priced,
            self.guesses_price(
                attempt.estimated_cost_usd.is_some(),
                attempt.prompt_tokens,
                priced,
            ),
        );
        if let Some(error) = unpriced.filter(|_| ledger.run.cost_guardrail_in_force()) {
            ledger.run.report_pricing_error(&error);
            return (data, Err(CoreRunnerError::ModelUsage(error)));
        }
        (data, Ok(()))
    }

    /// Whether `cost`, the price of a call, is a guess: from rates nobody gave, or of a call
    /// whose usage the provider did not report.
    fn guesses_price(&self, provider_priced: bool, prompt_tokens: u64, cost: Option<f64>) -> bool {
        cost.is_some_and(|cost| {
            (!provider_priced && !crate::session::meter::rates_known(&self.config))
                || (prompt_tokens == 0 && cost == 0.0)
        })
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
    user_prompt: &[MessagePart],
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
    if let Some(current_turn_start) = messages.iter().rposition(|message| {
        !user_prompt.is_empty() && message.role == "user" && message.content == user_prompt
    }) {
        return caller_messages
            .into_iter()
            .chain(messages.into_iter().skip(current_turn_start))
            .collect();
    }

    // What the run started from: the stored rows, then the caller's own messages.
    let prior = [persisted_prefix, caller_messages.clone()].concat();
    if messages.starts_with(&prior) {
        return caller_messages
            .into_iter()
            .chain(messages.into_iter().skip(prior.len()))
            .collect();
    }

    // The run was compacted. What it goes on from is its summary with everything after it, also
    // the kept turns that are stored already: they come after the summary now.
    let mut new_messages: Vec<_> =
        match crate::runner::transcript::new_compaction_message(&messages, &prior) {
            Some(start) => messages.into_iter().skip(start).collect(),
            None => messages
                .into_iter()
                .filter(|message| !prior.contains(message))
                .collect(),
        };
    if !user_prompt.is_empty()
        && !new_messages
            .iter()
            .any(|message| message.role == "user" && message.content == user_prompt)
    {
        new_messages.insert(0, ChatMessage::with_parts("user", user_prompt.to_vec()));
    }
    caller_messages.extend(new_messages);
    caller_messages
}

fn persist_run_spans(
    logger: &SqliteWalLogger,
    result: &AgentResult,
    initial_history_len: usize,
    run_usage: &RunUsage,
    run_span_id: &str,
    secrets: &StoredSecrets,
) {
    let (compacted, summary_calls) = {
        let state = run_usage.state.lock();
        (state.compacted, state.summary_calls.clone())
    };
    // After a compaction the history is the task, the summary and the turns kept: this run's
    // messages start after the summary, not after the history the run was given.
    let first_new = if compacted {
        result
            .history
            .iter()
            .rposition(crate::compaction::is_compaction_message)
            .map_or(0, |summary| summary + 1)
    } else {
        initial_history_len
    };
    let new_messages = result.history.iter().skip(first_new);
    let assistant_count = new_messages
        .clone()
        .filter(|message| message.role == "assistant")
        .count();
    let (summaries, replies): (Vec<_>, Vec<_>) = result
        .model_usages
        .iter()
        .enumerate()
        .partition(|(position, _)| summary_calls.contains(position));
    // The replies whose messages the compaction removed, and the summary calls.
    let removed_replies = if compacted {
        replies.len().saturating_sub(assistant_count)
    } else {
        0
    };
    for (_, usage) in replies[..removed_replies].iter().chain(&summaries) {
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
    let mut usage_iter = replies[removed_replies..].iter().map(|(_, usage)| *usage);

    let mut current_model_span = run_span_id.to_string();
    for message in new_messages {
        let (entity_type, name, mut output) = match message.role.as_str() {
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
        secrets.value(&mut output);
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

/// Gives up the staged output of a call whose run ends before it is published.
async fn discard_output(tool: &Arc<dyn ToolBackend>, invocations: usize) {
    for _ in 0..invocations {
        let _ = tool.finish_tool_output(false).await;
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
        for i in 0..12 {
            history.push(message("assistant", &format!("a{i}")));
            history.push(message("tool", &"x".repeat(20_000)));
        }
        let mut window = WindowRuntime::new(&config);
        window.start(&history, &crate::prompt_parts("the task"));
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
        /// The history of every request.
        pub(crate) asked: Mutex<Vec<Vec<ChatMessage>>>,
        /// Every turn reply stops at the reply limit (`length`) when set.
        pub(crate) cut_off: bool,
        /// Billed attempts that failed before the next turn reply (taken by that reply).
        pub(crate) retried_before_next: Mutex<Vec<crate::models::AttemptUsage>>,
        /// Every request: its kind, the tools it carried and the prompt count it was sent with.
        pub(crate) sent: Mutex<Vec<(CallKind, usize, u64)>>,
        /// The first call of this kind reports a failed attempt, then the token is cancelled and
        /// the call never ends.
        pub(crate) retry_then_cancel: Option<RetryThenCancel>,
    }

    pub(crate) struct RetryThenCancel {
        pub(crate) kind: CallKind,
        /// The wait before the next attempt.
        pub(crate) delay_ms: u64,
        pub(crate) usage: crate::models::AttemptUsage,
        pub(crate) token: CancellationToken,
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
                asked: Mutex::new(Vec::new()),
                cut_off: false,
                retried_before_next: Mutex::new(Vec::new()),
                sent: Mutex::new(Vec::new()),
                retry_then_cancel: None,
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
            tools: &[serde_json::Value],
            _schema: Option<&serde_json::Value>,
            options: &ModelCallOptions,
            on_event: &mut (dyn FnMut(ModelEvent) + Send),
        ) -> Result<ModelReply, ModelError> {
            self.requests
                .lock()
                .unwrap()
                .push((options.kind, history.len()));
            self.asked.lock().unwrap().push(history.to_vec());
            self.sent.lock().unwrap().push((
                options.kind,
                tools.len(),
                options.prompt.map_or(0, |prompt| prompt.tokens),
            ));
            // A provider refuses a history whose tool calls and results do not pair up.
            crate::history_shape::check_tool_pairing(history).map_err(|error| {
                ModelError::Other(format!("400 invalid_request_error: {error}"))
            })?;
            if let Some(retry) = &self.retry_then_cancel {
                if retry.kind == options.kind {
                    on_event(ModelEvent::Retry {
                        attempt: 1,
                        reason: retry.usage.reason.clone(),
                        status: None,
                        delay_ms: retry.delay_ms,
                        usage: Some(retry.usage.clone()),
                    });
                    retry.token.cancel();
                    std::future::pending::<()>().await;
                }
            }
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
            next.map(|response| {
                let mut reply = ModelReply::from_response(response);
                reply.failed_attempts =
                    std::mem::take(&mut *self.retried_before_next.lock().unwrap());
                if self.cut_off {
                    reply.finish = crate::models::FinishReason::Length;
                }
                reply
            })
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
mod run_usage_chain_tests {
    use super::*;

    #[test]
    fn a_job_launched_by_a_nested_run_that_returned_still_counts_in_the_root_run() {
        let root = RunUsage::new(
            None,
            BudgetLimits {
                max_total_tokens: Some(100),
                max_cost_usd: None,
                on_exceeded: "raise".into(),
            },
        );
        let nested = RunUsage::new(Some(root.clone()), BudgetLimits::default());
        let job = RunUsage::detached_scope(Some(nested.clone()));
        let job_run = RunUsage::new(Some(job.clone()), BudgetLimits::default());
        let delta = |tokens| UsageTotals {
            prompt_tokens: tokens,
            ..UsageTotals::default()
        };
        job_run.add(&delta(40)).unwrap();
        nested.close();
        job_run.add(&delta(80)).unwrap();
        assert_eq!(
            root.snapshot().prompt_tokens,
            120,
            "the root got both additions"
        );
        assert_eq!(
            nested.snapshot().prompt_tokens,
            40,
            "an ended run takes nothing more"
        );
        assert_eq!(
            job.totals_and_forwarded().1.prompt_tokens,
            40,
            "the part the launching run took"
        );
        let trip = job_run
            .exceeded()
            .expect("the root's budget bounds the job");
        assert_eq!(trip.reason, "Token budget of 100 exceeded");
        root.close();
        job_run.add(&delta(1)).unwrap();
        assert_eq!(root.snapshot().prompt_tokens, 120);
        assert!(job_run.exceeded().is_none(), "no open run's budget is left");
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
        checkpointed_prompt(core, crate::prompt_parts("go"), None, cancel, resume).await
    }

    async fn checkpointed_prompt(
        core: &CoreRunner,
        prompt: Vec<MessagePart>,
        history: Option<Vec<ChatMessage>>,
        cancel: CancellationToken,
        resume: bool,
    ) -> Result<AgentResult, String> {
        let mut on_event = |_event: crate::types::StreamEvent| {};
        core.run_with_history_events(
            "trace".into(),
            None,
            prompt,
            history,
            None,
            Some(&mut on_event),
            Some(cancel),
            Some(RunnerCheckpointOptions {
                run_id: "cancelled-run".into(),
                resume,
                execution_fingerprint: "fixture".into(),
            }),
            None,
        )
        .await
    }

    /// The store's database file is a link, whose target ish leaves as it is: the run says so, as an
    /// event and in its result.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_run_reports_that_its_store_is_not_private() {
        let dir = tempfile::tempdir().unwrap();
        let (target, link) = (dir.path().join("real.db"), dir.path().join("runs.db"));
        std::fs::write(&target, b"").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let core = CoreRunner::with_config(
            Arc::new(Script::new(vec![Ok(response(
                Some("done"),
                Vec::new(),
                100,
                10,
                0,
            ))])),
            Vec::new(),
            2,
            crate::barrier::ArtifactBarrierConfig::default(),
            crate::RunnerConfig {
                wal_logger: Some(crate::persistence::SqliteWalLogger::new(&link).unwrap()),
                ..dollar_rates()
            },
        );
        let mut events = Vec::new();
        let mut on_event = |event: crate::types::StreamEvent| events.push(event);
        let result = core
            .run_with_history_streaming_cancellable(
                "trace".into(),
                None,
                "go".into(),
                None,
                &mut on_event,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let reported: Vec<_> = result
            .warnings
            .iter()
            .filter(|warning| warning.code == "store_not_private")
            .collect();
        assert_eq!(reported.len(), 1, "{:?}", result.warnings);
        assert!(reported[0].message.contains("not a regular file"));
        assert!(events
            .iter()
            .any(|e| e.event_type == "warning" && e.data["code"] == "store_not_private"));
    }

    #[tokio::test]
    async fn a_resumed_run_keeps_its_task_verbatim_through_a_compaction() {
        resume_keeps_the_task(crate::prompt_parts("go"), None).await;
    }

    #[tokio::test]
    async fn a_resumed_run_keeps_an_image_only_task_through_a_compaction() {
        resume_keeps_the_task(vec![crate::loop_acceptance::pixel()], None).await;
    }

    #[tokio::test]
    async fn a_resumed_run_without_a_prompt_keeps_the_task_of_its_history() {
        resume_keeps_the_task(Vec::new(), Some(vec![ChatMessage::user("go")])).await;
    }

    async fn resume_keeps_the_task(prompt: Vec<MessagePart>, history: Option<Vec<ChatMessage>>) {
        let task = history
            .as_ref()
            .map_or(prompt.clone(), |history| history[0].content.clone());
        let dir = tempfile::tempdir().unwrap();
        let logger =
            crate::persistence::SqliteWalLogger::new(dir.path().join("runner.sqlite")).unwrap();
        let config = crate::RunnerConfig {
            context_window_tokens: Some(32_768),
            context_max_output_tokens: Some(1_024),
            wal_logger: Some(logger.clone()),
            ..dollar_rates()
        };
        let core = |script: &Arc<Script>| {
            CoreRunner::with_config(
                script.clone(),
                vec![Arc::new(Bulk {
                    name: "read",
                    size: 2_000,
                })],
                20,
                crate::barrier::ArtifactBarrierConfig::default(),
                config.clone(),
            )
        };
        // The saved history ends with a nudge (a user message) after the last checkpoint's turn.
        let first = Arc::new(Script::new(vec![
            Ok(response(
                None,
                vec![call("c1", "read", serde_json::json!({}))],
                100,
                10,
                0,
            )),
            Ok(response(None, Vec::new(), 100, 10, 0)),
            Ok(response(
                None,
                vec![call("c2", "read", serde_json::json!({}))],
                100,
                10,
                0,
            )),
            Err(crate::models::ModelError::Other("the process died".into())),
        ]));
        checkpointed_prompt(
            &core(&first),
            prompt.clone(),
            history.clone(),
            CancellationToken::new(),
            false,
        )
        .await
        .expect_err("the run fails at its fourth request");
        // The host checks the interrupted request had no effect and marks the run ready again.
        let record = logger
            .get_runner_checkpoint("cancelled-run")
            .unwrap()
            .unwrap();
        logger
            .reconcile_runner_checkpoint(
                "cancelled-run",
                record.revision,
                record.sequence,
                &record.state_json,
                0.0,
            )
            .unwrap();
        // Resumed: the first request overflows and the run compacts.
        let second = Arc::new(Script::new(vec![
            Err(crate::models::ModelError::ContextOverflow(
                "maximum context length is 32768 tokens".into(),
            )),
            Ok(response(Some("done"), Vec::new(), 100, 10, 0)),
        ]));
        let resumed = checkpointed_prompt(
            &core(&second),
            prompt.clone(),
            history.clone(),
            CancellationToken::new(),
            true,
        )
        .await
        .unwrap();
        assert_eq!(resumed.content, "done");
        assert!(second.summary_calls() >= 1, "the resumed run compacted");
        assert!(
            resumed
                .history
                .iter()
                .any(|message| message.role == "user" && message.content == task),
            "the task is kept verbatim: {:?}",
            resumed.history
        );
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

    /// A model that cancels the run while it is asked, and never answers.
    struct CancelsWhileAsked(CancellationToken, std::sync::atomic::AtomicUsize);

    #[async_trait::async_trait]
    impl crate::models::ModelBackend for CancelsWhileAsked {
        async fn generate(
            &self,
            _history: &[ChatMessage],
        ) -> Result<crate::types::ModelResponse, String> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.0.cancel();
            std::future::pending().await
        }
    }

    const BOUND: std::time::Duration = std::time::Duration::from_secs(60);

    #[tokio::test]
    async fn a_run_cancelled_during_a_request_under_a_cost_cap_resumes_to_its_result() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let model = Arc::new(CancelsWhileAsked(cancel.clone(), Default::default()));
        let core = CoreRunner::with_config(
            model.clone(),
            Vec::new(),
            20,
            crate::barrier::ArtifactBarrierConfig::default(),
            crate::RunnerConfig {
                max_cost_usd: Some(5.0),
                cost_rate_provenance: Some(crate::types::CostRateProvenance {
                    source: "test-rate-card".into(),
                    revision: "v1".into(),
                    expires_at_unix: 4_000_000_000.0,
                }),
                wal_logger: Some(
                    crate::persistence::SqliteWalLogger::new(dir.path().join("runner.sqlite"))
                        .unwrap(),
                ),
                ..dollar_rates()
            },
        );
        let first = tokio::time::timeout(BOUND, checkpointed(&core, cancel, false))
            .await
            .expect("the cancelled run ends")
            .unwrap();
        assert_eq!(first.stop_reason, StopReason::Cancelled);
        assert!(!first.cost_estimate_complete);
        let resumed =
            tokio::time::timeout(BOUND, checkpointed(&core, CancellationToken::new(), true))
                .await
                .expect("the resume ends")
                .expect("a finished run has nothing left to enforce");
        assert_eq!(resumed.stop_reason, StopReason::Cancelled);
        assert_eq!(model.1.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A tool that says it started and never returns.
    struct Hangs(Arc<tokio::sync::Notify>);

    #[async_trait::async_trait]
    impl crate::ToolBackend for Hangs {
        fn name(&self) -> &str {
            "hang"
        }
        fn description(&self) -> &str {
            "never returns"
        }
        fn schema_json(&self) -> Option<serde_json::Value> {
            Some(serde_json::json!({"type":"object","properties":{}}))
        }
        async fn call(&self, _arguments: serde_json::Value) -> Result<String, String> {
            self.0.notify_one();
            std::future::pending().await
        }
    }

    /// The process dies during a tool call; the host reconciles the checkpoint with `state` made
    /// from the saved one, and the run is resumed. Gives the result and the resumed run's model.
    async fn resume_after_a_death_in_a_tool(
        edit: impl Fn(&mut serde_json::Value),
    ) -> (Result<AgentResult, String>, Arc<Script>) {
        let dir = tempfile::tempdir().unwrap();
        let logger =
            crate::persistence::SqliteWalLogger::new(dir.path().join("runner.sqlite")).unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let core = |script: &Arc<Script>| {
            CoreRunner::with_config(
                script.clone(),
                vec![Arc::new(Hangs(started.clone()))],
                20,
                crate::barrier::ArtifactBarrierConfig::default(),
                crate::RunnerConfig {
                    wal_logger: Some(logger.clone()),
                    ..dollar_rates()
                },
            )
        };
        let first = Arc::new(Script::new(vec![Ok(response(
            None,
            vec![call("c1", "hang", serde_json::json!({}))],
            100,
            10,
            0,
        ))]));
        let first = core(&first);
        tokio::time::timeout(BOUND, async {
            tokio::select! {
                _ = checkpointed(&first, CancellationToken::new(), false) => {
                    panic!("the tool never returns")
                }
                () = started.notified() => {}
            }
        })
        .await
        .expect("the tool started");
        let record = logger
            .get_runner_checkpoint("cancelled-run")
            .unwrap()
            .unwrap();
        let mut state = serde_json::from_str(&record.state_json).unwrap();
        edit(&mut state);
        logger
            .reconcile_runner_checkpoint(
                "cancelled-run",
                record.revision,
                record.sequence,
                &state.to_string(),
                0.0,
            )
            .unwrap();
        let second = Arc::new(Script::new(vec![Ok(response(
            Some("done"),
            Vec::new(),
            100,
            10,
            0,
        ))]));
        let resumed = tokio::time::timeout(
            BOUND,
            checkpointed(&core(&second), CancellationToken::new(), true),
        )
        .await
        .expect("the resumed run ends");
        (resumed, second)
    }

    #[tokio::test]
    async fn a_checkpoint_reconciled_as_it_was_saved_in_a_tool_call_goes_on() {
        let (resumed, _) = resume_after_a_death_in_a_tool(|_| {}).await;
        let resumed = resumed.unwrap();
        assert_eq!(resumed.content, "done");
        crate::history_shape::check_tool_pairing(&resumed.history).unwrap();
        assert!(resumed.history.iter().any(|message| {
            message.tool_call_id.as_deref() == Some("c1")
                && message.text() == crate::history_shape::UNFINISHED_CALL_RESULT
        }));
    }

    /// A checkpoint's call without a result is answered, never executed: the tool here never returns.
    #[tokio::test]
    async fn a_checkpoint_call_that_has_not_run_is_not_run_with_other_arguments() {
        let (resumed, _) = resume_after_a_death_in_a_tool(|state| {
            let calling = state["history"].as_array_mut().unwrap().iter_mut();
            for message in calling.filter(|message| message["tool_calls"].is_array()) {
                message["tool_calls"][0]["arguments"] = serde_json::json!("x");
            }
        })
        .await;
        let resumed = resumed.unwrap();
        assert!(resumed.history.iter().any(|message| {
            message.tool_call_id.as_deref() == Some("c1")
                && message.text() == crate::history_shape::UNFINISHED_CALL_RESULT
        }));
    }

    #[tokio::test]
    async fn a_checkpoint_with_null_content_on_a_tool_call_message_goes_on() {
        let (resumed, _) = resume_after_a_death_in_a_tool(|state| {
            let calling = state["history"].as_array_mut().unwrap().iter_mut();
            for message in calling.filter(|message| message["tool_calls"].is_array()) {
                message["content"] = serde_json::Value::Null;
            }
        })
        .await;
        assert_eq!(resumed.unwrap().content, "done");
    }

    #[tokio::test]
    async fn a_checkpoint_reconciled_with_a_broken_history_is_refused_before_any_request() {
        let (resumed, model) = resume_after_a_death_in_a_tool(|state| {
            let stray = serde_json::to_value(ChatMessage::tool("x", "c7", None)).unwrap();
            state["history"].as_array_mut().unwrap().insert(0, stray);
        })
        .await;
        let error = resumed.unwrap_err();
        assert!(error.contains("InvalidHistoryError"), "{error}");
        assert_eq!(model.request_count(), 0);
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

    fn delete_call(id: &str) -> ToolCall {
        call(id, "delete", serde_json::json!({}))
    }

    /// Run until the approval pause: its details.
    async fn paused(core: &CoreRunner, history: Option<Vec<ChatMessage>>) -> serde_json::Value {
        let prompt = if history.is_some() { "" } else { "go" };
        let error = core
            .run_with_history_events_typed(
                "approval".into(),
                None,
                prompt.into(),
                history,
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
        let mut state = details.paused_state.clone();
        state["snapshot_id"] = details.snapshot_id.clone().into();
        state["call_id"] = details.action["id"].clone();
        state
    }

    /// The paused history with the approved call's result.
    fn approved(paused: &serde_json::Value) -> Vec<ChatMessage> {
        let mut history: Vec<ChatMessage> =
            serde_json::from_value(paused["history"].clone()).unwrap();
        history.push(ChatMessage::tool(
            "deleted".to_string(),
            paused["call_id"].as_str().unwrap().to_string(),
            Some("delete".to_string()),
        ));
        history
    }

    fn capped(script: &Arc<Script>, max_turns: usize, config: RunnerConfig) -> CoreRunner {
        CoreRunner::with_config(
            script.clone(),
            vec![
                Arc::new(Bulk {
                    name: "read",
                    size: 4,
                }),
                Arc::new(Delete),
            ],
            max_turns,
            crate::barrier::ArtifactBarrierConfig::default(),
            config,
        )
    }

    fn resuming(paused: &serde_json::Value, config: RunnerConfig) -> RunnerConfig {
        RunnerConfig {
            spent: Some(
                ish_data_plane::approvals::RunSpent::parse(&paused["spent"])
                    .expect("the pause says what the run had used"),
            ),
            ..config
        }
    }

    fn with_stored_arguments(arguments: &serde_json::Value) -> Vec<ChatMessage> {
        vec![
            ChatMessage::user("go"),
            ChatMessage {
                role: "assistant".into(),
                content: Vec::new(),
                name: None,
                tool_calls: Some(vec![call("c0", "read", arguments.clone())]),
                tool_call_id: None,
            },
            ChatMessage::tool("read", "c0", Some("read".into())),
        ]
    }

    /// The arguments of the stored call `c0` in `history`.
    fn stored_arguments(history: &[ChatMessage]) -> serde_json::Value {
        let calls = history.iter().flat_map(|m| m.tool_calls.iter().flatten());
        calls
            .filter(|call| call.id == "c0")
            .map(|call| call.arguments.clone())
            .next()
            .expect("the stored call")
    }

    #[tokio::test]
    async fn a_compaction_on_request_holds_only_object_arguments() {
        let text = serde_json::json!("[1]");
        let empty = serde_json::json!({});
        // too short for a summary: the history goes back
        let script = Arc::new(Script::new(Vec::new()));
        let asked = CompactRequest {
            system_prompt: None,
            history: with_stored_arguments(&text),
            instructions: None,
            reported_tokens: None,
        };
        let core = capped(&script, 4, dollar_rates());
        let mut quiet = |_| {};
        let report = core.compact_on_request(asked, &mut quiet, None).await;
        let report = report.unwrap();
        assert!(!report.compacted);
        assert_eq!(stored_arguments(&report.history), empty);

        // long replies between the task and the call: they are summarized, the call is kept
        let mut history = with_stored_arguments(&text);
        let replies = ["alpha ", "beta "].map(|word| ChatMessage::assistant(word.repeat(4_000)));
        history.splice(1..1, replies);
        let asked = CompactRequest {
            system_prompt: None,
            history,
            instructions: None,
            reported_tokens: None,
        };
        let report = core.compact_on_request(asked, &mut quiet, None).await;
        let report = report.unwrap();
        assert!(report.compacted);
        assert!(script.summary_calls() > 0);
        assert_eq!(stored_arguments(&report.history), empty);
        for asked in script.asked.lock().unwrap().iter() {
            let calls = asked.iter().flat_map(|m| m.tool_calls.iter().flatten());
            assert!(calls.into_iter().all(|call| call.arguments.is_object()));
        }
    }

    #[tokio::test]
    async fn a_stored_call_has_object_arguments_in_the_result_a_pause_and_the_request() {
        use serde_json::json;
        for (stored, read) in [
            (json!(r#"{"path":"a"}"#), json!({"path": "a"})),
            (json!("[1]"), json!({})),
            (json!("x"), json!({})),
            (json!(5), json!({})),
            (json!(null), json!({})),
            // text is read once
            (json!(r#""{\"path\":\"a\"}""#), json!({})),
        ] {
            let script = Arc::new(Script::new(vec![
                Ok(response(None, vec![delete_call("d1")], 10, 1, 0)),
                Ok(response(Some("done"), Vec::new(), 10, 1, 0)),
            ]));
            let core = capped(&script, 4, dollar_rates());
            let pause = paused(&core, Some(with_stored_arguments(&stored))).await;
            let history: Vec<ChatMessage> =
                serde_json::from_value(pause["history"].clone()).unwrap();
            assert_eq!(stored_arguments(&history), read, "{stored}");

            let done = core
                .run_with_history(
                    "t".into(),
                    None,
                    "go".into(),
                    Some(with_stored_arguments(&stored)),
                )
                .await
                .unwrap();
            assert_eq!(stored_arguments(&done.history), read, "{stored}");
            for asked in script.asked.lock().unwrap().iter() {
                assert_eq!(stored_arguments(asked), read, "{stored}");
            }
        }
    }

    #[tokio::test]
    async fn a_run_resumed_after_an_approval_counts_on_and_keeps_its_turn_cap() {
        let script = Arc::new(Script::new(vec![
            Ok(response(None, vec![read_call()], 10, 1, 1)),
            Ok(response(None, vec![delete_call("d1")], 20, 2, 0)),
            Ok(response(None, vec![delete_call("d2")], 30, 3, 0)),
            Ok(response(
                Some("the last turn's answer"),
                Vec::new(),
                40,
                4,
                0,
            )),
            Ok(response(Some("a turn too many"), Vec::new(), 40, 4, 0)),
        ]));
        let first = paused(&capped(&script, 4, dollar_rates()), None).await;
        let spent = &first["spent"];
        assert_eq!(spent["turns"], 2);
        assert_eq!(spent["tool_calls"], 2);
        assert_eq!(spent["prompt_tokens"], 30);
        assert_eq!(spent["completion_tokens"], 3);
        assert_eq!(spent["reasoning_tokens"], 1);
        assert_eq!(spent["cost_usd"], 36.0);
        assert_eq!(spent["cost_estimate_complete"], true);
        assert_eq!(spent["max_turns"], 4);

        // Approved twice; each resume asks for far more turns than the run had.
        let core = capped(&script, 100, resuming(&first, dollar_rates()));
        let second = paused(&core, Some(approved(&first))).await;
        assert_eq!(second["spent"]["turns"], 3);
        assert_eq!(second["spent"]["tool_calls"], 3);
        assert_eq!(second["spent"]["prompt_tokens"], 60);
        assert_eq!(second["spent"]["max_turns"], 4);
        assert!(
            second["spent"]["duration_ms"].as_f64() > first["spent"]["duration_ms"].as_f64(),
            "{second}"
        );

        let core = capped(&script, 100, resuming(&second, dollar_rates()));
        let result = core
            .run_with_history(
                "approval".into(),
                None,
                String::new(),
                Some(approved(&second)),
            )
            .await
            .unwrap();
        assert_eq!(result.prompt_tokens, 100);
        assert_eq!(result.completion_tokens, 10);
        assert_eq!(result.total_cost_usd, 120.0);
        assert_eq!(result.tool_calls_count, 3);
        assert!(result.duration_ms > second["spent"]["duration_ms"].as_f64().unwrap());
        assert_eq!(script.request_count(), 4);
    }

    #[tokio::test]
    async fn a_run_paused_on_its_last_turn_makes_no_request_after_the_approval() {
        let script = Arc::new(Script::new(vec![
            Ok(response(None, vec![delete_call("d1")], 20, 2, 0)),
            Ok(response(Some("a turn too many"), Vec::new(), 40, 4, 0)),
        ]));
        let first = paused(&capped(&script, 1, dollar_rates()), None).await;
        let result = capped(&script, 5, resuming(&first, dollar_rates()))
            .run_with_history(
                "approval".into(),
                None,
                String::new(),
                Some(approved(&first)),
            )
            .await
            .unwrap();
        assert_eq!(result.stop_reason, StopReason::MaxTurns);
        assert_eq!(result.total_tokens, 22);
        assert_eq!(script.request_count(), 1);
    }

    #[tokio::test]
    async fn a_resume_cannot_exceed_the_original_token_and_cost_caps() {
        let caps = RunnerConfig {
            max_total_tokens: Some(50),
            max_cost_usd: Some(50.0),
            on_budget_exceeded: "raise".into(),
            cost_rate_provenance: Some(crate::types::CostRateProvenance {
                source: "test-rate-card".into(),
                revision: "v1".into(),
                expires_at_unix: 4_000_000_000.0,
            }),
            ..dollar_rates()
        };
        for (tokens, cost, own_tokens, own_cost) in [
            // The original caps hold when the resume asks for more, or for none.
            (Some(50), None, Some(1_000), None),
            (Some(50), None, None, None),
            (None, Some(50.0), None, Some(1_000.0)),
            (None, Some(50.0), None, None),
            // The resume's own lower cap holds too.
            (Some(1_000), None, Some(50), None),
        ] {
            let script = Arc::new(Script::new(vec![
                Ok(response(None, vec![delete_call("d1")], 40, 0, 0)),
                Ok(response(None, vec![read_call()], 11, 0, 0)),
                Ok(response(Some("over the cap"), Vec::new(), 1, 0, 0)),
            ]));
            let with = |max_total_tokens, max_cost_usd| RunnerConfig {
                max_total_tokens,
                max_cost_usd,
                ..caps.clone()
            };
            let first = paused(&capped(&script, 9, with(tokens, cost)), None).await;
            let core = capped(&script, 9, resuming(&first, with(own_tokens, own_cost)));
            let error = core
                .run_with_history(
                    "approval".into(),
                    None,
                    String::new(),
                    Some(approved(&first)),
                )
                .await
                .expect_err("40 before the pause and 11 after it are over 50");
            assert!(error.to_lowercase().contains("budget"), "{error}");
            assert_eq!(script.request_count(), 2);
        }
    }

    #[tokio::test]
    async fn the_stored_snapshot_and_its_resume_plan_carry_what_the_run_had_used() {
        let logger = crate::persistence::SqliteWalLogger::in_memory().unwrap();
        let stored = logger.clone();
        let script = Arc::new(Script::new(vec![Ok(response(
            None,
            vec![delete_call("d1")],
            20,
            2,
            0,
        ))]));
        let mut core = capped(&script, 7, dollar_rates());
        core.config.wal_logger = Some(logger.clone());
        let first = paused(&core, None).await;
        let mut session = crate::approval_resume::ApprovalResumeSession::begin(
            logger,
            first["snapshot_id"].as_str().unwrap(),
            None,
            true,
            None,
        )
        .unwrap();
        let planned = serde_json::to_value(&session.plan).unwrap();
        assert_eq!(planned["spent"], first["spent"]);
        assert_eq!(planned["spent"]["max_turns"], 7);
        // Saving the resume's progress keeps it.
        session.save_progress(&approved(&first)).unwrap();
        let plan =
            crate::approval_resume::previous_spent(&stored, first["snapshot_id"].as_str().unwrap())
                .unwrap();
        assert_eq!(plan, session.plan.spent);
    }

    #[tokio::test]
    async fn a_new_checkpoint_of_a_resumed_run_starts_from_what_was_used() {
        let dir = tempfile::tempdir().unwrap();
        let logger =
            crate::persistence::SqliteWalLogger::new(dir.path().join("runner.sqlite")).unwrap();
        let script = Arc::new(Script::new(vec![
            Ok(response(None, vec![delete_call("d1")], 20, 2, 0)),
            Err(crate::models::ModelError::Configuration("broken".into())),
        ]));
        let first = paused(&capped(&script, 7, dollar_rates()), None).await;
        let mut core = capped(&script, 7, resuming(&first, dollar_rates()));
        core.config.wal_logger = Some(logger.clone());
        core.run_with_history_events_typed(
            "approval".into(),
            None,
            "".into(),
            Some(approved(&first)),
            None,
            None,
            None,
            Some(crate::RunnerCheckpointOptions {
                run_id: "resumed".into(),
                execution_fingerprint: "f".into(),
                resume: false,
            }),
            None,
        )
        .await
        .expect_err("the model fails");
        let record = logger.get_runner_checkpoint("resumed").unwrap().unwrap();
        let state: serde_json::Value = serde_json::from_str(&record.state_json).unwrap();
        assert_eq!(state["next_turn"], 1);
        assert_eq!(state["total_tool_calls"], 1);
        assert_eq!(state["prompt_tokens"], 20);
        assert_eq!(state["total_cost_usd"], 24.0);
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

    #[test]
    fn a_call_with_an_invalid_cost_still_counts_in_the_enclosing_run() {
        let script = Arc::new(Script::new(Vec::new()));
        let core = runner(&script, 1, dollar_rates());
        let root = RunUsage::new(None, BudgetLimits::default());
        let mut ledger =
            UsageLedger::new(RunUsage::new(Some(root.clone()), BudgetLimits::default()));
        let mut reply = response(Some("x"), Vec::new(), 100, 10, 0);
        reply.estimated_cost_usd = Some(f64::NAN);
        let error = core
            .record_call(&mut ledger, crate::model_adapter::usage_of(&reply))
            .unwrap_err();
        assert!(matches!(
            error,
            CoreRunnerError::ModelUsage(ModelUsageError::InvalidEstimatedCost)
        ));
        let totals = root.snapshot();
        assert_eq!((totals.prompt_tokens, totals.completion_tokens), (100, 10));
        assert!(!totals.cost_estimate_complete);
    }

    #[tokio::test]
    async fn a_later_run_with_the_callers_archive_store_can_read_an_earlier_compactions_archive() {
        let archives = Arc::new(parking_lot::Mutex::new(std::collections::BTreeMap::new()));
        let config = RunnerConfig {
            context_archives: Some(archives.clone()),
            ..window_config()
        };
        let first = runner(&chunked_script(), 12_000, config)
            .run("first".into(), Some("sys".into()), "the task".into())
            .await
            .unwrap();
        let key = archives
            .lock()
            .keys()
            .next()
            .cloned()
            .expect("the compaction's archive is kept with the caller");
        // A new run on the returned history (a session's next turn) reads it.
        let second = Arc::new(Script::new(vec![
            Ok(response(
                None,
                vec![call(
                    "r1",
                    CONTEXT_ARCHIVE_TOOL_NAME,
                    serde_json::json!({"archive_id": format!("$SOURCE_DATA:{key}")}),
                )],
                100,
                10,
                0,
            )),
            Ok(response(Some("read it"), Vec::new(), 100, 10, 0)),
        ]));
        // No window: the page read stays in the history instead of being compacted again.
        let unlimited = RunnerConfig {
            context_archives: Some(archives.clone()),
            ..RunnerConfig::default()
        };
        let result = runner(&second, 10, unlimited)
            .run_with_history("second".into(), None, "again".into(), Some(first.history))
            .await
            .unwrap();
        let answer = result
            .history
            .iter()
            .find(|message| message.tool_call_id.as_deref() == Some("r1"))
            .unwrap()
            .text();
        let page: serde_json::Value = serde_json::from_str(&answer)
            .unwrap_or_else(|_| panic!("the archive was read: {answer}"));
        assert!(page.to_string().contains("xxxx"), "{page}");
    }

    #[tokio::test]
    async fn an_archive_call_without_an_object_is_answered_and_the_run_goes_on() {
        let archives = Arc::new(parking_lot::Mutex::new(std::collections::BTreeMap::new()));
        let config = RunnerConfig {
            context_archives: Some(archives.clone()),
            ..window_config()
        };
        let first = runner(&chunked_script(), 12_000, config)
            .run("first".into(), Some("sys".into()), "the task".into())
            .await
            .unwrap();
        let key = archives.lock().keys().next().cloned().unwrap();
        for bad in [
            serde_json::json!("{\"archive_id\": "),
            serde_json::Value::Null,
            serde_json::json!(["archive_id", key]),
        ] {
            let ask = |id: &str, arguments| {
                Ok(response(
                    None,
                    vec![call(id, CONTEXT_ARCHIVE_TOOL_NAME, arguments)],
                    100,
                    10,
                    0,
                ))
            };
            let script = Arc::new(Script::new(vec![
                ask("bad", bad.clone()),
                ask("good", serde_json::json!({"archive_id": key})),
                Ok(response(Some("read it"), Vec::new(), 100, 10, 0)),
            ]));
            let unlimited = RunnerConfig {
                context_archives: Some(archives.clone()),
                ..RunnerConfig::default()
            };
            let result = runner(&script, 10, unlimited)
                .run_with_history(
                    "second".into(),
                    None,
                    "again".into(),
                    Some(first.history.clone()),
                )
                .await
                .unwrap_or_else(|error| panic!("{bad} ended the run: {error}"));
            let answer = |id: &str| {
                let mut history = result.history.iter();
                let answer = history.find(|message| message.tool_call_id.as_deref() == Some(id));
                answer.unwrap().text()
            };
            assert!(answer("bad").contains("archive_id"), "{}", answer("bad"));
            assert!(answer("good").contains("xxxx"), "{}", answer("good"));
        }
    }

    /// A `session_id` run that was compacted: the next run of the session goes on from the summary,
    /// not from every stored row again, and can read what the summary replaced.
    #[tokio::test]
    async fn a_session_goes_on_from_its_summary_and_reads_the_archive() {
        let logger = crate::persistence::SqliteWalLogger::in_memory().unwrap();
        let config = RunnerConfig {
            wal_logger: Some(logger.clone()),
            ..window_config()
        };
        let old: Vec<ChatMessage> = (0..3)
            .flat_map(|i| {
                [
                    ChatMessage::user(format!("old question {i}")),
                    ChatMessage::assistant("old answer"),
                ]
            })
            .collect();
        let first = runner(&chunked_script(), 12_000, config)
            .run_with_session_history_cancellable(
                "first".into(),
                Some("sys".into()),
                "the task".into(),
                Some(old),
                Some("s1".into()),
                None,
            )
            .await
            .unwrap();
        let summary = first
            .history
            .iter()
            .find(|message| crate::compaction::is_compaction_message(message))
            .expect("the run was compacted")
            .text();
        let start = summary.find("context_archive_").unwrap();
        let key = &summary[start..start + "context_archive_".len() + 64];
        let second = Arc::new(Script::new(vec![
            Ok(response(
                None,
                vec![call(
                    "r1",
                    CONTEXT_ARCHIVE_TOOL_NAME,
                    serde_json::json!({"archive_id": format!("$SOURCE_DATA:{key}")}),
                )],
                100,
                10,
                0,
            )),
            Ok(response(Some("read it"), Vec::new(), 100, 10, 0)),
        ]));
        let unlimited = RunnerConfig {
            wal_logger: Some(logger),
            ..RunnerConfig::default()
        };
        let result = runner(&second, 10, unlimited)
            .run_with_session_history_cancellable(
                "second".into(),
                Some("sys".into()),
                "again".into(),
                None,
                Some("s1".into()),
                None,
            )
            .await
            .unwrap();
        // The system prompt, what the first run ended with (less its system prompt), the prompt.
        assert_eq!(
            second.requests.lock().unwrap()[0].1,
            first.history.len() + 1,
            "the rows the summary replaced are not sent again"
        );
        let page = result
            .history
            .iter()
            .find(|message| message.tool_call_id.as_deref() == Some("r1"))
            .unwrap()
            .text();
        assert!(page.contains("old question"), "{page}");
    }

    #[tokio::test]
    async fn a_compacted_runs_spans_carry_each_reply_with_its_own_usage() {
        let logger = crate::persistence::SqliteWalLogger::in_memory().unwrap();
        let config = RunnerConfig {
            wal_logger: Some(logger.clone()),
            ..window_config()
        };
        let old = (0..20)
            .map(|i| ChatMessage::user(format!("old {i}")))
            .collect();
        let script = chunked_script();
        runner(&script, 12_000, config)
            .run_with_history(
                "spans".into(),
                Some("sys".into()),
                "the task".into(),
                Some(old),
            )
            .await
            .unwrap();
        let outputs: Vec<serde_json::Value> = logger
            .list_spans("spans")
            .unwrap()
            .into_iter()
            .filter_map(|(_, _, _, _, output, _)| serde_json::from_str(&output?).ok())
            .collect();
        let last = outputs
            .iter()
            .find(|output| output["content"][0]["text"] == "all done")
            .unwrap_or_else(|| panic!("the last reply has a span: {outputs:?}"));
        assert_eq!(last["usage"]["prompt_tokens"], 5_000);
        // Every model call has one span: the two replies and the summary calls.
        let billed = outputs
            .iter()
            .filter(|output| output["usage"].is_object())
            .count();
        assert_eq!(billed, 2 + script.summary_calls());
    }

    #[tokio::test]
    async fn the_last_turns_request_is_counted_with_its_prompt() {
        let script = Arc::new(Script::new(vec![
            Ok(response(
                None,
                vec![call("c0", "read", serde_json::json!({}))],
                1_000,
                10,
                0,
            )),
            Ok(response(Some("done"), Vec::new(), 1_100, 10, 0)),
        ]));
        CoreRunner::with_config(
            script.clone(),
            vec![Arc::new(Bulk {
                name: "read",
                size: 10,
            })],
            2,
            crate::barrier::ArtifactBarrierConfig::default(),
            window_config(),
        )
        .run("cap".into(), Some("sys".into()), "the task".into())
        .await
        .unwrap();
        let last = script.sent.lock().unwrap()[1].2;
        assert!(
            last >= 1_000 + 10 + crate::replies::TURN_CAP_PROMPT.len() as u64,
            "the prompt of the last turn is part of the request: {last}"
        );
    }

    /// A model that never answers; the run is cancelled while it waits.
    struct NeverAnswers(CancellationToken);

    #[async_trait::async_trait]
    impl crate::models::ModelBackend for NeverAnswers {
        async fn generate(
            &self,
            _history: &[ChatMessage],
        ) -> Result<crate::types::ModelResponse, String> {
            self.0.cancel();
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn a_cancelled_model_call_leaves_the_cost_estimate_incomplete() {
        let unpriced = RunnerConfig {
            prompt_cost_per_million_tokens: 0.0,
            completion_cost_per_million_tokens: 0.0,
            ..RunnerConfig::default()
        };
        for (config, complete) in [(dollar_rates(), false), (unpriced, true)] {
            let cancel = CancellationToken::new();
            let core = CoreRunner::with_config(
                Arc::new(NeverAnswers(cancel.clone())),
                Vec::new(),
                2,
                crate::barrier::ArtifactBarrierConfig::default(),
                config,
            );
            let run = core.run_with_source_data_cancellable(
                "cancelled".into(),
                None,
                "go".into(),
                Default::default(),
                Some(cancel),
            );
            let result = tokio::time::timeout(std::time::Duration::from_secs(30), run)
                .await
                .expect("the run ends")
                .unwrap();
            assert_eq!(result.stop_reason, StopReason::Cancelled);
            assert_eq!(result.cost_estimate_complete, complete);
        }
    }

    /// The summary call that reuses the conversation's prefix sends the run's tools: its history
    /// holds tool calls.
    #[tokio::test]
    async fn a_summary_call_over_the_conversation_carries_the_tools() {
        let script = Arc::new(Script::new(vec![
            Ok(response(
                None,
                vec![call("c0", "read", serde_json::json!({}))],
                100,
                10,
                0,
            )),
            Ok(response(Some("done"), Vec::new(), 1_100, 10, 0)),
        ]));
        let config = RunnerConfig {
            compaction_ceiling: Some(10_000),
            ..window_config()
        };
        runner(&script, 11_000, config)
            .run("tools".into(), Some("sys".into()), "the task".into())
            .await
            .unwrap();
        let sent = script.sent.lock().unwrap();
        let summary = sent
            .iter()
            .find(|(kind, ..)| *kind == CallKind::Summary)
            .expect("a summary call was made");
        assert_eq!(summary.1, sent[0].1);
        assert!(summary.1 >= 1);
    }

    #[tokio::test]
    async fn a_chunked_compaction_is_in_the_totals_with_its_cost() {
        let script = chunked_script();
        let mut kinds = Vec::new();
        // What a UI that adds up the `usage` events shows.
        let mut shown = (0, 0, 0.0);
        let result = {
            let mut on_event = |event: crate::types::StreamEvent| match event.event_type.as_str() {
                "compaction" => {
                    let tokens = |name: &str| event.data[name].as_i64().unwrap_or_default();
                    assert!(tokens("context_used") > 0, "{}", event.data);
                    assert!(
                        tokens("context_used_before") > tokens("context_used"),
                        "{}",
                        event.data
                    );
                    let archive = event.data["archive_id"].as_str().unwrap_or_default();
                    assert!(archive.starts_with("context_archive_"), "{}", event.data);
                    assert!(event.data.get("archive").is_none(), "one name for it");
                    kinds.push(event.data["kind"].as_str().unwrap_or_default().to_string());
                }
                "usage" => {
                    shown.0 += event.data["prompt_tokens"].as_u64().unwrap();
                    shown.1 += event.data["completion_tokens"].as_u64().unwrap();
                    shown.2 += event.data["cost_usd"].as_f64().unwrap();
                }
                "tool_start" => {
                    assert!(event.data.get("history").is_none(), "one copy a call");
                }
                _ => {}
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
        assert_eq!(
            shown,
            (
                result.prompt_tokens,
                result.completion_tokens,
                result.total_cost_usd
            )
        );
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

    async fn typed_error(core: &CoreRunner, session_id: Option<&str>) -> CoreRunnerError {
        let checkpoint = core.config.wal_logger.is_some() && session_id.is_none();
        core.run_with_history_events_typed(
            "typed".into(),
            Some("sys".into()),
            "the task".into(),
            None,
            session_id.map(str::to_string),
            None,
            None,
            checkpoint.then(|| RunnerCheckpointOptions {
                run_id: "typed".into(),
                execution_fingerprint: "f".into(),
                resume: false,
            }),
            None,
        )
        .await
        .expect_err("the run fails")
    }

    #[tokio::test]
    async fn a_failed_summary_call_is_the_models_own_failure() {
        for (failure, code) in [
            (
                ModelError::MissingCredential {
                    message: "no key".into(),
                    variables: vec!["SOME_API_KEY".into()],
                },
                "auth_required",
            ),
            (
                ModelError::ProviderResponse {
                    status: Some(500),
                    message: "down".into(),
                    retry_after_seconds: None,
                },
                "model_failure",
            ),
        ] {
            let script = chunked_script();
            *script.fail_first_summary.lock().unwrap() = Some(failure.clone());
            let error = typed_error(&runner(&script, 12_000, window_config()), None).await;
            assert_eq!(error, CoreRunnerError::ModelFailure(failure));
            assert_eq!(error.abi_error_details().0, Some(code));
        }
    }

    /// A read-only tool whose calls fail in a way the run goes on from.
    struct FailsRecoverably {
        observation: bool,
    }

    #[async_trait::async_trait]
    impl crate::ToolBackend for FailsRecoverably {
        fn name(&self) -> &str {
            "read"
        }
        fn description(&self) -> &str {
            "fails"
        }
        fn schema_json(&self) -> Option<serde_json::Value> {
            Some(serde_json::json!({"type":"object","properties":{}}))
        }
        fn read_only(&self) -> bool {
            true
        }
        fn parallel_safe(&self) -> bool {
            true
        }
        async fn call(&self, _arguments: serde_json::Value) -> Result<String, String> {
            Err("broken".into())
        }
        async fn call_classified(
            &self,
            _arguments: serde_json::Value,
        ) -> Result<String, ToolCallError> {
            Err(if self.observation {
                ToolCallError::RecoverableObservation("broken".into())
            } else {
                ToolCallError::Recoverable("broken".into())
            })
        }
    }

    #[tokio::test]
    async fn every_failed_tool_call_leaves_its_own_span_in_the_trace() {
        for observation in [false, true] {
            for calls in [1, 3] {
                let logger = crate::persistence::SqliteWalLogger::in_memory().unwrap();
                let script = Arc::new(Script::new(vec![
                    Ok(response(None, five_reads()[..calls].to_vec(), 1, 1, 0)),
                    Ok(response(Some("done"), Vec::new(), 1, 1, 0)),
                ]));
                let core = CoreRunner::with_config(
                    script,
                    vec![Arc::new(FailsRecoverably { observation })],
                    20,
                    crate::barrier::ArtifactBarrierConfig::default(),
                    crate::RunnerConfig {
                        wal_logger: Some(logger.clone()),
                        ..dollar_rates()
                    },
                );
                let result = core
                    .run_with_history("trace".into(), None, "go".into(), None)
                    .await
                    .unwrap();
                assert_eq!(result.content, "done");
                let failures = logger
                    .list_spans("trace")
                    .unwrap()
                    .into_iter()
                    .filter(|(_, _, name, entity_type, output, _)| {
                        name.as_deref() == Some("read")
                            && entity_type == "tool"
                            && output.as_deref() == Some(r#"{"status":"error"}"#)
                    })
                    .count();
                assert_eq!(failures, calls, "observation {observation}");
            }
        }
    }

    /// A read-only tool that counts the outputs it was told to publish or discard.
    struct Staged {
        fails: bool,
        finished: Arc<std::sync::Mutex<Vec<bool>>>,
    }

    #[async_trait::async_trait]
    impl crate::ToolBackend for Staged {
        fn name(&self) -> &str {
            "read"
        }
        fn description(&self) -> &str {
            "stages"
        }
        fn schema_json(&self) -> Option<serde_json::Value> {
            Some(serde_json::json!({"type":"object","properties":{}}))
        }
        async fn call(&self, _arguments: serde_json::Value) -> Result<String, String> {
            Ok("read".into())
        }
        async fn call_classified(
            &self,
            _arguments: serde_json::Value,
        ) -> Result<String, ToolCallError> {
            if self.fails {
                Err(ToolCallError::Recoverable("not there".into()))
            } else {
                Ok("read".into())
            }
        }
        async fn finish_tool_output(&self, accepted: bool) -> Result<(), String> {
            self.finished.lock().unwrap().push(accepted);
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_failed_hook_after_a_call_discards_its_staged_output() {
        use crate::interceptors::LifecycleEvent::*;
        for (event, fails) in [(AfterTool, false), (ToolError, true)] {
            let script = Arc::new(Script::new(vec![Ok(response(
                None,
                five_reads()[..1].to_vec(),
                1,
                1,
                0,
            ))]));
            let finished: Arc<std::sync::Mutex<Vec<bool>>> = Default::default();
            let tool = Staged {
                fails,
                finished: finished.clone(),
            };
            let mut core = CoreRunner::with_config(
                script,
                vec![Arc::new(tool)],
                10,
                crate::barrier::ArtifactBarrierConfig::default(),
                dollar_rates(),
            );
            core.config.lifecycle_observer = Some(Arc::new(FailsAt(event)));
            typed_error(&core, None).await;
            let finished = finished.lock().unwrap();
            assert!(
                !finished.is_empty() && !finished.contains(&true),
                "{finished:?}"
            );
        }
    }

    /// A read-only tool whose call (or whose output check) fails.
    struct Fails {
        in_check: bool,
    }

    #[async_trait::async_trait]
    impl crate::ToolBackend for Fails {
        fn name(&self) -> &str {
            "read"
        }
        fn description(&self) -> &str {
            "fails"
        }
        fn schema_json(&self) -> Option<serde_json::Value> {
            Some(serde_json::json!({"type":"object","properties":{}}))
        }
        fn read_only(&self) -> bool {
            true
        }
        fn parallel_safe(&self) -> bool {
            true
        }
        async fn call(&self, _arguments: serde_json::Value) -> Result<String, String> {
            Ok("read".into())
        }
        async fn call_classified(
            &self,
            _arguments: serde_json::Value,
        ) -> Result<String, ToolCallError> {
            if self.in_check {
                Ok("read".into())
            } else {
                Err(ToolCallError::Fatal("broken".into()))
            }
        }
        async fn finish_tool_output(&self, _accepted: bool) -> Result<(), String> {
            if self.in_check {
                Err("broken".into())
            } else {
                Ok(())
            }
        }
    }

    #[tokio::test]
    async fn a_fatal_tool_failure_has_the_same_kind_in_a_batch_and_alone() {
        for in_check in [false, true] {
            for calls in [1, 2] {
                let script = Arc::new(Script::new(vec![Ok(response(
                    None,
                    five_reads()[..calls].to_vec(),
                    1,
                    1,
                    0,
                ))]));
                let core = CoreRunner::with_config(
                    script,
                    vec![Arc::new(Fails { in_check })],
                    20,
                    crate::barrier::ArtifactBarrierConfig::default(),
                    dollar_rates(),
                );
                assert_eq!(
                    typed_error(&core, None).await,
                    CoreRunnerError::ToolExecution("broken".into()),
                    "in_check {in_check}, {calls} calls"
                );
            }
        }
    }

    /// Fails at one event.
    struct FailsAt(crate::interceptors::LifecycleEvent);

    #[async_trait::async_trait]
    impl crate::interceptors::LifecycleObserver for FailsAt {
        async fn dispatch(
            &self,
            event: crate::interceptors::LifecycleEvent,
            _context: &mut crate::interceptors::LifecycleContext,
            _chunk: Option<&str>,
        ) -> Result<(), String> {
            if event == self.0 {
                Err("the hook broke".into())
            } else {
                Ok(())
            }
        }

        fn dispatch_chunk(
            &self,
            _context: &crate::interceptors::LifecycleContext,
            _chunk: &str,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_failed_lifecycle_hook_is_a_hook_failure() {
        use crate::interceptors::LifecycleEvent::*;
        for event in [BeforeModel, AfterModel, BeforeTool, AfterTool] {
            let script = Arc::new(Script::new(vec![Ok(response(
                None,
                five_reads()[..1].to_vec(),
                1,
                1,
                0,
            ))]));
            let mut core = runner(&script, 10, dollar_rates());
            core.config.lifecycle_observer = Some(Arc::new(FailsAt(event)));
            let error = typed_error(&core, None).await;
            assert_eq!(
                error,
                CoreRunnerError::LifecycleHook("the hook broke".into())
            );
            assert_eq!(error.abi_error_details().0, Some("lifecycle_hook_failed"));
        }
    }

    #[tokio::test]
    async fn a_store_that_cannot_be_used_is_a_checkpoint_or_session_history_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runner.sqlite");
        let logger = crate::persistence::SqliteWalLogger::new(&path).unwrap();
        let broken = rusqlite::Connection::open(&path).unwrap();
        broken
            .execute_batch(
                "INSERT INTO session_messages (session_id, role, content_json, tool_calls_json, created_at)
                 VALUES ('s', 'assistant', '[]', 'not json', 1.0);
                 CREATE TRIGGER refuse BEFORE INSERT ON runner_checkpoints
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .unwrap();
        let script = Arc::new(Script::new(Vec::new()));
        let mut core = runner(&script, 10, dollar_rates());
        core.config.wal_logger = Some(logger);
        let error = typed_error(&core, None).await;
        assert!(
            matches!(&error, CoreRunnerError::Checkpoint(RunnerCheckpointError::Execution(text))
                if text.contains("refused")),
            "{error:?}"
        );
        let error = typed_error(&core, Some("s")).await;
        assert!(
            matches!(&error, CoreRunnerError::SessionHistory(text)
                if text.starts_with("invalid stored tool calls")),
            "{error:?}"
        );
        assert_eq!(script.request_count(), 0);
    }

    /// A tool that asks for approval, or fails when asked whether it does.
    struct AsksApproval(Result<bool, String>);

    #[async_trait::async_trait]
    impl crate::ToolBackend for AsksApproval {
        fn name(&self) -> &str {
            "read"
        }
        fn description(&self) -> &str {
            "asks"
        }
        fn schema_json(&self) -> Option<serde_json::Value> {
            Some(serde_json::json!({"type":"object","properties":{}}))
        }
        fn read_only(&self) -> bool {
            true
        }
        fn parallel_safe(&self) -> bool {
            true
        }
        fn requires_approval(&self) -> Result<bool, String> {
            self.0.clone()
        }
        async fn call(&self, _arguments: serde_json::Value) -> Result<String, String> {
            panic!("the call was not approved")
        }
    }

    fn asking(answer: Result<bool, String>, calls: usize) -> CoreRunner {
        CoreRunner::with_config(
            Arc::new(Script::new(vec![Ok(response(
                None,
                five_reads()[..calls].to_vec(),
                1,
                1,
                0,
            ))])),
            vec![Arc::new(AsksApproval(answer))],
            20,
            crate::barrier::ArtifactBarrierConfig::default(),
            dollar_rates(),
        )
    }

    #[tokio::test]
    async fn a_failed_approval_question_is_a_tool_failure() {
        for calls in [1, 2] {
            let error = typed_error(&asking(Err("no policy".into()), calls), None).await;
            assert_eq!(
                error,
                CoreRunnerError::ToolExecution("no policy".into()),
                "{calls} calls"
            );
            assert_eq!(error.abi_error_details().0, Some("tool_execution"));
        }
    }

    #[tokio::test]
    async fn an_approval_snapshot_that_cannot_be_saved_is_a_checkpoint_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runner.sqlite");
        let logger = crate::persistence::SqliteWalLogger::new(&path).unwrap();
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER refuse BEFORE INSERT ON snapshots
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .unwrap();
        let mut core = asking(Ok(true), 1);
        core.config.wal_logger = Some(logger);
        let error = typed_error(&core, Some("s")).await;
        assert!(
            matches!(&error, CoreRunnerError::Checkpoint(RunnerCheckpointError::Execution(text))
                if text.contains("refused")),
            "{error:?}"
        );
        assert_eq!(error.abi_error_details().0, Some("checkpoint_error"));
    }

    /// A run cancelled in a call of `kind` after one attempt of it failed (40 + 4 + 2 tokens), with
    /// `delay_ms` to wait before the next one.
    async fn cancelled_after_a_failed_attempt(
        kind: crate::models::CallKind,
        delay_ms: u64,
    ) -> (crate::types::AgentResult, Vec<serde_json::Value>) {
        let cancel = CancellationToken::new();
        let mut script = Script::new(vec![Ok(response(None, five_reads(), 100, 10, 3))]);
        script.retry_then_cancel = Some(RetryThenCancel {
            kind,
            delay_ms,
            usage: crate::models::AttemptUsage {
                prompt_tokens: 40,
                completion_tokens: 4,
                reasoning_tokens: 2,
                reason: "overloaded".into(),
                ..Default::default()
            },
            token: cancel.clone(),
        });
        let mut usages = Vec::new();
        let mut on_event = |event: crate::types::StreamEvent| {
            if event.event_type == "usage" {
                usages.push(event.data);
            }
        };
        let core = runner(&Arc::new(script), 12_000, window_config());
        let run = core.run_with_history_events_typed(
            "cancelled".into(),
            Some("sys".into()),
            "the task".into(),
            None,
            None,
            Some(&mut on_event),
            Some(cancel),
            None,
            None,
        );
        let result = Box::pin(tokio::time::timeout(
            std::time::Duration::from_secs(30),
            run,
        ))
        .await
        .expect("the cancel ends the run")
        .unwrap();
        assert_eq!(result.stop_reason, StopReason::Cancelled);
        (result, usages)
    }

    #[tokio::test]
    async fn a_failed_attempt_reported_before_a_cancel_is_counted() {
        use crate::models::CallKind;
        // (tokens of the calls that ended, ...) then the failed attempt's own.
        for (kind, prompt, completion, reasoning) in
            [(CallKind::Turn, 0, 0, 0), (CallKind::Summary, 100, 10, 3)]
        {
            let (result, usages) = cancelled_after_a_failed_attempt(kind, 3_600_000).await;
            assert_eq!(result.prompt_tokens, prompt + 40, "{kind:?}");
            assert_eq!(result.completion_tokens, completion + 4, "{kind:?}");
            assert_eq!(result.reasoning_tokens, reasoning + 2, "{kind:?}");
            assert_eq!(
                result.total_cost_usd,
                (prompt + 40 + 2 * (completion + 4)) as f64,
                "{kind:?}"
            );
            assert!(
                result.cost_estimate_complete,
                "{kind:?}: the call was waiting to try again, so nothing unknown was billed"
            );
            assert_eq!(
                usages.last().unwrap()["prompt_tokens"],
                40,
                "{kind:?}: {usages:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_attempt_under_way_at_a_cancel_leaves_the_cost_incomplete() {
        use crate::models::CallKind;
        for kind in [CallKind::Turn, CallKind::Summary] {
            let (result, _) = cancelled_after_a_failed_attempt(kind, 0).await;
            assert!(result.prompt_tokens >= 40, "{kind:?}");
            assert!(!result.cost_estimate_complete, "{kind:?}");
        }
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
        assert!(
            !result.cost_estimate_complete,
            "the provider bills the call that was cut off, for an unknown amount"
        );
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
    async fn a_reply_cut_off_at_the_limit_that_crosses_the_budget_ends_a_summarize_and_exit_run() {
        let script = Arc::new(Script {
            cut_off: true,
            ..Script::new(vec![
                Ok(response(
                    Some("a long answer, cut"),
                    Vec::new(),
                    900,
                    200,
                    0,
                )),
                Ok(response(Some("more"), Vec::new(), 900, 200, 0)),
            ])
        });
        let core = CoreRunner::with_config(
            script.clone(),
            Vec::new(),
            10,
            crate::barrier::ArtifactBarrierConfig::default(),
            RunnerConfig {
                max_total_tokens: Some(1_000),
                on_budget_exceeded: "summarize_and_exit".into(),
                ..RunnerConfig::default()
            },
        );
        let result = core
            .run("budget".into(), None, "the task".into())
            .await
            .unwrap();
        assert_eq!(
            result.content,
            "Budget limit reached. Token budget of 1000 exceeded."
        );
        assert_eq!(result.stop_reason, StopReason::EndTurn);
        assert_eq!(
            script.request_count(),
            1,
            "no request after the budget tripped"
        );
        assert_eq!(result.total_tokens, 1_100);
    }

    #[tokio::test]
    async fn an_unpriced_failed_attempt_keeps_the_tokens_of_the_reply_that_succeeded() {
        let script = Arc::new(Script::new(vec![Ok(response(
            Some("answer"),
            Vec::new(),
            200,
            20,
            0,
        ))]));
        // A billed retry with cache tokens the run's rates cannot price, under a cost cap.
        script
            .retried_before_next
            .lock()
            .unwrap()
            .push(crate::models::AttemptUsage {
                attempt: 0,
                prompt_tokens: 100,
                cached_prompt_tokens: 50,
                cache_write_tokens: 0,
                completion_tokens: 10,
                reasoning_tokens: 0,
                estimated_cost_usd: None,
                reason: "overloaded".into(),
            });
        let scope = crate::usage_scopes::JobUsageScope::launch();
        let core = CoreRunner::with_config(
            script.clone(),
            Vec::new(),
            5,
            crate::barrier::ArtifactBarrierConfig::default(),
            RunnerConfig {
                max_cost_usd: Some(1_000_000.0),
                cost_rate_provenance: Some(crate::types::CostRateProvenance {
                    source: "test-rate-card".into(),
                    revision: "v1".into(),
                    expires_at_unix: 4_000_000_000.0,
                }),
                usage_scope: Some(scope.id().to_string()),
                ..dollar_rates()
            },
        );
        let error = core
            .run("unpriced".into(), None, "go".into())
            .await
            .expect_err("the cost cap cannot be enforced");
        assert!(error.contains("cached prompt usage"), "{error}");
        let usage = scope.usage().total;
        assert_eq!(
            usage.prompt_tokens,
            100 + 200,
            "the reply that succeeded counts"
        );
        assert_eq!(usage.completion_tokens, 10 + 20);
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
    async fn a_usage_event_names_the_reasoning_and_cache_write_tokens() {
        let mut answered = response(Some("answered"), Vec::new(), 300, 20, 8);
        answered.cache_write_tokens = 40;
        let script = Arc::new(Script::new(vec![Ok(answered)]));
        script
            .retried_before_next
            .lock()
            .unwrap()
            .push(crate::models::AttemptUsage {
                attempt: 0,
                prompt_tokens: 200,
                cached_prompt_tokens: 0,
                cache_write_tokens: 30,
                completion_tokens: 9,
                reasoning_tokens: 5,
                estimated_cost_usd: None,
                reason: "the stream broke".into(),
            });
        let mut seen = Vec::new();
        let mut on_event = |event: crate::types::StreamEvent| {
            if event.event_type == "usage" {
                seen.push((
                    event.data["prompt_tokens"].as_u64().unwrap(),
                    event.data["cache_write_tokens"].as_u64(),
                    event.data["reasoning_tokens"].as_u64(),
                ));
            }
        };
        runner(&script, 10, window_config())
            .run_with_history_streaming("u".into(), None, "go".into(), None, &mut on_event)
            .await
            .unwrap();
        assert_eq!(
            seen,
            vec![(200, Some(30), Some(5)), (300, Some(40), Some(8))]
        );
    }

    /// Answers each of its first four turns with the same call written as text that did not parse.
    struct BrokenTextCalls(std::sync::atomic::AtomicUsize);

    #[async_trait::async_trait]
    impl crate::ModelBackend for BrokenTextCalls {
        async fn generate(
            &self,
            _history: &[ChatMessage],
        ) -> Result<crate::types::ModelResponse, String> {
            Err("unused".into())
        }
        async fn call(
            &self,
            _history: &[ChatMessage],
            _tools: &[serde_json::Value],
            _schema: Option<&serde_json::Value>,
            _options: &crate::models::ModelCallOptions,
            _on_event: &mut (dyn FnMut(crate::models::ModelEvent) + Send),
        ) -> Result<crate::models::ModelReply, ModelError> {
            let number = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let text = if number < 4 { "<tool_call>{" } else { "done" };
            let mut reply = crate::models::ModelReply::from_response(response(
                Some(text),
                Vec::new(),
                100,
                10,
                0,
            ));
            reply.text_call_error =
                (number < 4).then(|| "the <tool_call> block is not closed.".into());
            Ok(reply)
        }
    }

    #[tokio::test]
    async fn a_repeated_call_written_as_broken_text_gets_the_nudge() {
        let core = CoreRunner::with_config(
            Arc::new(BrokenTextCalls(Default::default())),
            Vec::new(),
            20,
            crate::barrier::ArtifactBarrierConfig::default(),
            window_config(),
        );
        let result = core.run("t".into(), None, "go".into()).await.unwrap();
        assert_eq!(result.content, "done");
        let nudge = crate::stuck::stuck_nudge(3);
        let nudged: Vec<bool> = result
            .history
            .iter()
            .filter(|m| m.role == "user" && m.text().contains("not closed"))
            .map(|m| m.text().contains(&nudge))
            .collect();
        assert_eq!(nudged, [false, false, true, false]);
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
        // The error names the request's size, the part of it no compaction removes, and the window.
        for size in [
            "the request is",
            "of which the system prompt, tools and task are",
            "the context window is 32768 tokens",
        ] {
            assert!(error.contains(size), "{error}");
        }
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

#[cfg(test)]
mod tool_warning_tests {
    use super::usage_test_support::{call, response};
    use super::*;
    use crate::models::{ModelCallOptions, ModelError, ModelEvent, ModelReply, ModelWarning};
    use crate::types::ModelResponse;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const REPLY_CODES: [&str; 2] = ["thinking_dropped", "temperature_dropped"];

    /// Every reply carries both warnings a model raises on each call it applies to; the first two
    /// ask for a tool, the third answers.
    struct WarningModel {
        calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl crate::ModelBackend for WarningModel {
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
            let number = self.calls.fetch_add(1, Ordering::SeqCst);
            let tool_calls = if number < 2 {
                let arguments = serde_json::json!({"n": number});
                vec![call(&format!("c{number}"), "missing", arguments)]
            } else {
                Vec::new()
            };
            let content = tool_calls.is_empty().then_some("done");
            let mut reply = ModelReply::from_response(response(content, tool_calls, 10, 2, 0));
            reply.warnings = REPLY_CODES
                .map(|code| ModelWarning {
                    code: code.into(),
                    message: "m".into(),
                })
                .to_vec();
            Ok(reply)
        }
    }

    /// A dropped thinking block and a dropped temperature are told once a run, not once a call.
    #[tokio::test]
    async fn a_reply_warning_is_told_once_a_run() {
        let model = Arc::new(WarningModel {
            calls: AtomicUsize::new(0),
        });
        let runner = CoreRunner::with_config(
            model.clone(),
            Vec::new(),
            5,
            crate::barrier::ArtifactBarrierConfig::default(),
            RunnerConfig::default(),
        );
        let mut events = Vec::new();
        let mut on_event = |event: crate::types::StreamEvent| {
            if event.event_type == "warning" {
                events.push(event.data["code"].as_str().unwrap_or_default().to_string());
            }
        };
        let result = runner
            .run_with_history_streaming("warned".into(), None, "go".into(), None, &mut on_event)
            .await
            .unwrap();
        assert_eq!(result.content, "done");
        assert_eq!(model.calls.load(Ordering::SeqCst), 3);
        for code in REPLY_CODES {
            let told = result.warnings.iter().filter(|w| w.code == code).count();
            assert_eq!(told, 1, "{code}: {:?}", result.warnings);
            let streamed = events.iter().filter(|event| *event == code).count();
            assert_eq!(streamed, 1, "{code}: {events:?}");
        }
    }

    /// A fact about the host is told once a run, each code on its own; every other warning each time.
    #[test]
    fn a_fact_about_the_host_is_told_once_a_run() {
        let mut on_event: Option<&mut (dyn FnMut(crate::types::StreamEvent) + Send)> = None;
        let mut warnings = Vec::new();
        for _ in 0..2 {
            let raised = ONCE_A_RUN.iter().copied().chain(["output_incomplete"]);
            let raised = raised.map(|code| ish_data_plane::tool_backend::ToolWarning {
                code: code.into(),
                message: "m".into(),
            });
            emit_tool_warnings(&mut on_event, &mut warnings, raised.collect());
        }
        let codes: Vec<&str> = warnings.iter().map(|w| w.code.as_str()).collect();
        assert_eq!(
            codes,
            [
                "supervisor_fallback",
                "cgroup_unavailable",
                "memory_limit_unavailable",
                "output_incomplete",
                "output_incomplete"
            ]
        );
    }
}
