use super::*;
use crate::schedule::{path_in_session, Step};
use crate::types::MessagePart;
use ish_data_plane::events::RefusedBy;
use ish_data_plane::tool_backend::PreparedToolInvocation;
use tokio_util::sync::CancellationToken;

/// One call of a reply, checked before anything runs.
pub(crate) enum PreparedCall {
    /// Run the tool with these (normalised) arguments.
    Run {
        call: ToolCall,
        canonical_name: String,
        tool: Arc<dyn ToolBackend>,
        arguments: serde_json::Value,
    },
    /// An unknown tool or bad arguments: the model gets this text as the
    /// call's result and nothing runs.
    Reject {
        call: ToolCall,
        by: RefusedBy,
        message: String,
    },
}

pub(crate) struct PreparedBatch {
    pub(crate) calls: Vec<PreparedCall>,
    pub(crate) classes: Vec<crate::schedule::CallClass>,
}

pub(crate) enum ToolCallCompletion {
    Completed(Result<String, ToolCallError>),
    Cancelled,
}

/// A tool call's completion with the result as typed parts (images stay).
pub(crate) enum ToolPartsCompletion {
    Completed(Result<ish_data_plane::tool_backend::ToolOutput, ToolCallError>),
    /// The run was cancelled before the call finished; `started` is false when nothing of the
    /// call ran (the token had fired before it began), so it has no output to finish.
    Cancelled {
        started: bool,
    },
}

/// Settings whose checks only the ordered path applies (masking with policy, data-plane access
/// control, lifecycle hooks): with any of them a reply's calls run one after another.
fn batching_disabled(config: &RunnerConfig) -> bool {
    config.secret_masker.is_some()
        || config.data_plane_policy.is_some()
        || config.data_plane_access_control.is_some()
        || config.async_data_plane_access_control.is_some()
        || config.lifecycle_observer.is_some()
}

/// The text of a tool result (its text parts).
pub(crate) async fn call_tool_with_cancellation(
    tool: Arc<dyn ToolBackend>,
    arguments: serde_json::Value,
    source_data: Option<&HashMap<String, String>>,
    cancellation: Option<&CancellationToken>,
    trace_id: Option<&str>,
    parent_span_id: Option<&str>,
) -> ToolCallCompletion {
    match call_tool_parts_with_cancellation(
        tool,
        arguments,
        source_data,
        cancellation,
        trace_id,
        parent_span_id,
    )
    .await
    {
        ToolPartsCompletion::Cancelled { .. } => ToolCallCompletion::Cancelled,
        ToolPartsCompletion::Completed(result) => ToolCallCompletion::Completed(
            result.map(|output| crate::types::parts_text(&output.parts)),
        ),
    }
}

/// How long a cancelled run still waits for a host call it awaits through the cancel (a tool that
/// can change state, a host persistence hook, a fleet job): the call has its `__ish_cancel` notice, and
/// when it has not returned within this time the run stops waiting, the call fails with
/// [`did_not_return_after_cancellation`] and the run ends cancelled. A shorter handler timeout still wins.
/// One value for every kind of host request. A host persistence hook given up on this way is a write
/// with an unknown outcome: Rust treats it as failed (as any failed hook), does not retry it, and
/// ignores the completion if it comes later, so the host's store may or may not hold that record.
pub const CANCELLED_CALL_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// The error of a host's tool call that the cancel of the run kept from starting: nothing of it ran.
pub const CANCELLED_BEFORE_START: &str = "operation cancelled before the call started";

/// The words every "did not return after cancellation" failure carries.
pub(crate) const DID_NOT_RETURN_AFTER_CANCELLATION: &str = "did not return after cancellation";

/// The failure of a host call the run stopped waiting for ([`CANCELLED_CALL_GRACE`]); `what` names it.
pub fn did_not_return_after_cancellation(what: &str) -> String {
    format!(
        "{what} {DID_NOT_RETURN_AFTER_CANCELLATION} within {} s: the run stopped waiting for it and ignores its result",
        CANCELLED_CALL_GRACE.as_secs()
    )
}

/// A call awaited through a cancel: its result, or `None` when it had not returned
/// [`CANCELLED_CALL_GRACE`] after the token fired.
async fn await_through_cancel<T>(
    call: impl std::future::Future<Output = T>,
    cancellation: Option<&CancellationToken>,
) -> Option<T> {
    let Some(cancellation) = cancellation else {
        return Some(call.await);
    };
    tokio::pin!(call);
    tokio::select! {
        biased;
        result = &mut call => return Some(result),
        () = cancellation.cancelled() => {}
    }
    tokio::time::timeout(CANCELLED_CALL_GRACE, call).await.ok()
}

/// The completion of a call awaited through a cancel once the token fired: a call that did not
/// return in time (here or in its host request) is a failure recorded on the tool call; any other
/// result of a cancelled call is a cancellation.
fn after_cancel(
    tool: &dyn ToolBackend,
    result: Option<Result<ish_data_plane::tool_backend::ToolOutput, ToolCallError>>,
) -> Option<ToolPartsCompletion> {
    let abandoned = match &result {
        None => true,
        Some(Err(
            ToolCallError::Recoverable(text)
            | ToolCallError::RecoverableObservation(text)
            | ToolCallError::Fatal(text),
        )) => text.contains(DID_NOT_RETURN_AFTER_CANCELLATION),
        Some(Ok(_) | Err(ToolCallError::NotStarted(_))) => false,
    };
    abandoned.then(|| {
        ToolPartsCompletion::Completed(Err(ToolCallError::Recoverable(
            did_not_return_after_cancellation(&format!("tool '{}'", tool.name())),
        )))
    })
}

fn text_parts(text: String) -> ish_data_plane::tool_backend::ToolOutput {
    ish_data_plane::tool_backend::ToolOutput::text(text)
}

/// The completion of a call whose run was cancelled while it ran: a call that returned a result
/// keeps it (its effects happened, so the model is told), a call that failed after the cancel was
/// cancelled, and a call that never returned within the grace is a failure on the call.
fn finished_through_cancel(
    tool: &dyn ToolBackend,
    result: Option<Result<ish_data_plane::tool_backend::ToolOutput, ToolCallError>>,
) -> ToolPartsCompletion {
    match result {
        Some(Ok(output)) => ToolPartsCompletion::Completed(Ok(output)),
        Some(Err(ToolCallError::NotStarted(_))) => {
            ToolPartsCompletion::Cancelled { started: false }
        }
        result => {
            after_cancel(tool, result).unwrap_or(ToolPartsCompletion::Cancelled { started: true })
        }
    }
}

/// [`call_tool_parts_with_cancellation`] of the model's call that runs now: what it prints is shown
/// while it runs.
pub(crate) async fn call_tool_parts_live(
    tool: Arc<dyn ToolBackend>,
    arguments: serde_json::Value,
    source_data: Option<&HashMap<String, String>>,
    cancellation: Option<&CancellationToken>,
    trace_id: Option<&str>,
    parent_span_id: Option<&str>,
) -> ToolPartsCompletion {
    let live = crate::session::live_output::of_current_call();
    let call = call_tool_parts_with_cancellation(
        tool,
        arguments,
        source_data,
        cancellation,
        trace_id,
        parent_span_id,
    );
    ish_caps::live_output::with_live_output(live, call).await
}

/// Run one tool call that the policy of the task ([`crate::access`]) lets through, which may ask the user first.
pub(crate) async fn call_tool_parts_with_cancellation(
    tool: Arc<dyn ToolBackend>,
    arguments: serde_json::Value,
    source_data: Option<&HashMap<String, String>>,
    cancellation: Option<&CancellationToken>,
    trace_id: Option<&str>,
    parent_span_id: Option<&str>,
) -> ToolPartsCompletion {
    if cancellation.is_some_and(CancellationToken::is_cancelled) {
        return ToolPartsCompletion::Cancelled { started: false };
    }
    let admitted = match crate::access::current() {
        None => Ok(None),
        Some(access) => {
            let cancelled = async {
                match cancellation {
                    Some(token) => token.cancelled().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                () = cancelled => return ToolPartsCompletion::Cancelled { started: false },
                admitted = access.admit(&tool, &arguments) => admitted,
            }
        }
    };
    let admitted = match admitted {
        Ok(admitted) => admitted,
        Err(refusal) => {
            return ToolPartsCompletion::Completed(Err(ToolCallError::RecoverableObservation(
                refusal,
            )))
        }
    };
    let done = run_admitted(
        tool,
        arguments,
        source_data,
        cancellation,
        trace_id,
        parent_span_id,
    )
    .await;
    if let (Some(admitted), ToolPartsCompletion::Completed(result)) = (admitted, &done) {
        let told = match result {
            Ok(output) => Ok(ish_caps::mcp::tool_parts_text(&output.parts)),
            Err(error) => Err(crate::session::gate::message(error)),
        };
        admitted.done(told).await;
    }
    done
}

/// The discard of a staged invocation that is still owed. It is called at most once: it is awaited,
/// or dropped when the call has finished or its host never returned, or, when the call is dropped,
/// run on a task of its own.
struct OwedDiscard(Option<futures::future::BoxFuture<'static, ()>>);

impl OwedDiscard {
    fn new(tool: &Arc<dyn ToolBackend>, invocation: &PreparedToolInvocation) -> Self {
        let (tool, invocation) = (tool.clone(), invocation.clone());
        let scope = crate::subagents::CURRENT_CALL.try_with(Clone::clone).ok();
        Self(Some(Box::pin(async move {
            let discard = tool.discard_invocation(&invocation);
            match scope {
                // A task of its own still says which call is discarded.
                Some(scope) => crate::subagents::CURRENT_CALL.scope(scope, discard).await,
                None => discard.await,
            }
        })))
    }

    /// Discard now. A discard that is dropped half way goes on on its own task.
    async fn discard(mut self) {
        if let Some(discard) = self.0.as_mut() {
            discard.await;
        }
        self.0 = None;
    }

    /// Nothing is owed.
    fn forget(mut self) {
        self.0 = None;
    }
}

impl Drop for OwedDiscard {
    fn drop(&mut self) {
        if let (Some(discard), Ok(runtime)) = (self.0.take(), tokio::runtime::Handle::try_current())
        {
            runtime.spawn(discard);
        }
    }
}

/// Run one tool call under the run's cancellation token. Every call of a run, alone or in a batch,
/// goes through here: a call does not start once the token fired, an interruptible call is dropped
/// at the cancel, a call that must not be interrupted gets [`CANCELLED_CALL_GRACE`], and a staged
/// call is discarded when it does not finish.
async fn run_admitted(
    tool: Arc<dyn ToolBackend>,
    arguments: serde_json::Value,
    source_data: Option<&HashMap<String, String>>,
    cancellation: Option<&CancellationToken>,
    trace_id: Option<&str>,
    parent_span_id: Option<&str>,
) -> ToolPartsCompletion {
    let cancelled = || cancellation.is_some_and(CancellationToken::is_cancelled);
    if cancelled() {
        return ToolPartsCompletion::Cancelled { started: false };
    }
    // Asked again here: the calls of a reply may wait for each other, and the answer can change.
    if let Some(refusal) = crate::access::refusal(&tool) {
        return ToolPartsCompletion::Completed(Err(ToolCallError::RecoverableObservation(refusal)));
    }
    if tool.uses_staged_invocation() {
        let invocation = match tool.prepare_invocation(arguments).await {
            Ok(invocation) => invocation,
            Err(error) => return ToolPartsCompletion::Completed(Err(error)),
        };
        let owed = OwedDiscard::new(&tool, &invocation);
        if cancelled() {
            owed.discard().await;
            return ToolPartsCompletion::Cancelled { started: true };
        }
        // The stages only: whether the invocation is discarded is decided once, after them.
        let call = async {
            tool.normalize_invocation(&invocation).await?;
            tool.before_invocation(&invocation).await?;
            if cancelled() {
                return Err(ToolCallError::Fatal(
                    "StreamCancelled: execution cancelled".to_string(),
                ));
            }
            let result = tool.invoke_prepared(&invocation).await?;
            tool.after_invocation(&invocation, result).await
        };
        if tool.cancellation_interrupts_in_flight() {
            if let Some(cancellation) = cancellation {
                let ended = tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => None,
                    result = call => Some(result),
                };
                // A cancel that came while the call ended in the same poll wins, as in a call
                // without stages.
                return match ended {
                    Some(Ok(output)) if !cancellation.is_cancelled() => {
                        owed.forget();
                        ToolPartsCompletion::Completed(Ok(text_parts(output)))
                    }
                    ended => {
                        owed.discard().await;
                        match ended {
                            Some(result) if !cancellation.is_cancelled() => {
                                ToolPartsCompletion::Completed(result.map(text_parts))
                            }
                            _ => ToolPartsCompletion::Cancelled { started: true },
                        }
                    }
                };
            }
        }
        let result = await_through_cancel(call, cancellation)
            .await
            .map(|result| result.map(text_parts));
        match &result {
            Some(Err(_)) => {
                // A discard the cancel does not wait for goes on on its own task.
                let _ = await_through_cancel(owed.discard(), cancellation).await;
            }
            // It finished, or its host never returned: no stage of it is called again.
            Some(Ok(_)) | None => owed.forget(),
        }
        if cancelled() {
            match result {
                // It finished: its effects happened, so its result is kept, like that of a call
                // without stages.
                Some(Ok(output)) => ToolPartsCompletion::Completed(Ok(output)),
                result => after_cancel(tool.as_ref(), result)
                    .unwrap_or(ToolPartsCompletion::Cancelled { started: true }),
            }
        } else {
            match result {
                Some(result) => ToolPartsCompletion::Completed(result),
                None => ToolPartsCompletion::Cancelled { started: true },
            }
        }
    } else {
        let call = async {
            tool.call_parts(
                arguments,
                ToolCallContext {
                    source_data,
                    cancellation,
                    trace_id,
                    parent_span_id,
                },
            )
            .await
        };
        if tool.cancellation_interrupts_in_flight() {
            if let Some(cancellation) = cancellation {
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => ToolPartsCompletion::Cancelled { started: true },
                    result = call => if cancellation.is_cancelled() {
                        // The cancel came while the call ended in the same poll. It wins, as it
                        // does a moment earlier: what the model reads does not hang on which of
                        // the two was faster.
                        ToolPartsCompletion::Cancelled { started: true }
                    } else {
                        ToolPartsCompletion::Completed(result)
                    },
                }
            } else {
                ToolPartsCompletion::Completed(call.await)
            }
        } else {
            let result = await_through_cancel(call, cancellation).await;
            if cancelled() || matches!(result, Some(Err(ToolCallError::NotStarted(_)))) {
                finished_through_cancel(tool.as_ref(), result)
            } else {
                match result {
                    Some(result) => ToolPartsCompletion::Completed(result),
                    None => ToolPartsCompletion::Cancelled { started: true },
                }
            }
        }
    }
}

/// The `tool_start` of a call, as the model wrote it when it does not run.
pub(crate) fn emit_start(
    callback: &mut (dyn FnMut(crate::types::StreamEvent) + Send),
    call: &ToolCall,
    arguments: &serde_json::Value,
) {
    callback(crate::types::StreamEvent {
        event_type: "tool_start".to_string(),
        data: serde_json::json!({
            "name": call.name,
            "arguments": arguments,
            "id": call.id,
        }),
        ..Default::default()
    });
}

/// The `tool_end` of a call that did not run.
pub(crate) fn emit_refused_end(
    callback: &mut (dyn FnMut(crate::types::StreamEvent) + Send),
    call: &ToolCall,
    by: RefusedBy,
    message: &str,
) {
    callback(crate::types::StreamEvent {
        event_type: "tool_end".to_string(),
        data: serde_json::json!({
            "name": call.name,
            "result": message,
            "id": call.id,
            "failed": true,
            "refused": by,
        }),
        ..Default::default()
    });
}

/// The application's policy handler refused `call`, or failed, which refuses it too. That ends the
/// run with `error`; before it the call gets its two events. The handler may have been given the
/// values of the call's secrets, so what it says is masked.
pub(crate) fn refused_by_policy<'a>(
    on_event: &mut Option<&'a mut (dyn FnMut(crate::types::StreamEvent) + Send + 'a)>,
    masker: Option<&ish_data_plane::masking::SecretMasker>,
    call: &ToolCall,
    error: String,
) -> CoreRunnerError {
    let mask = |text: &str| masker.map_or_else(|| text.to_string(), |masker| masker.mask(text));
    let error = mask(&error);
    if let Some(callback) = on_event.as_deref_mut() {
        let mut arguments = call.arguments.clone();
        mask_texts(&mut arguments, &mask);
        emit_start(callback, call, &arguments);
        emit_refused_end(callback, call, RefusedBy::Policy, &error);
    }
    CoreRunnerError::DataPlane(error)
}

/// `mask` every text in `value`.
pub(crate) fn mask_texts(value: &mut serde_json::Value, mask: &impl Fn(&str) -> String) {
    match value {
        serde_json::Value::String(text) => *text = mask(text),
        serde_json::Value::Array(items) => {
            items.iter_mut().for_each(|item| mask_texts(item, mask));
        }
        serde_json::Value::Object(members) => {
            ish_data_plane::redact::mask_names(members, mask);
            members.values_mut().for_each(|item| mask_texts(item, mask));
        }
        _ => {}
    }
}

/// Result of checking one model-written call against the tools mounted.
pub(crate) enum Precheck {
    Ready {
        canonical_name: String,
        tool: Arc<dyn ToolBackend>,
        arguments: serde_json::Value,
    },
    /// The call does not run. `message` is what the model reads as its result.
    Reject { by: RefusedBy, message: String },
    /// Not one of the model-visible tools (the context archive reader):
    /// leave it to the ordered path.
    Defer,
}

/// What a call whose arguments are no JSON object is answered with: the model sends it again.
pub(crate) fn not_an_object_message(call: &ToolCall, schema: Option<&serde_json::Value>) -> String {
    let raw = match &call.arguments {
        serde_json::Value::String(raw) => raw.clone(),
        other => other.to_string(),
    };
    crate::tool_args::malformed_json_message(&call.name, &raw, schema)
}

impl CoreRunner {
    /// Names of the tools the model can call, sorted.
    pub(crate) fn model_tool_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .tools
            .values()
            .filter(|tool| tool.exposed_to_model() && crate::access::offered(tool))
            .map(|tool| tool.name().to_string())
            .collect();
        names.sort();
        names
    }

    /// Resolve the tool, accept the argument-name variants models emit,
    /// and check the arguments against the tool's schema.
    pub(crate) fn precheck_call(&self, call: &ToolCall) -> Precheck {
        if call.name.eq_ignore_ascii_case(CONTEXT_ARCHIVE_TOOL_NAME)
            && !self
                .tools
                .keys()
                .any(|name| name.eq_ignore_ascii_case(CONTEXT_ARCHIVE_TOOL_NAME))
        {
            return Precheck::Defer;
        }
        let tool = self
            .tools
            .get(&call.name)
            .filter(|tool| crate::access::offered(tool))
            .cloned()
            .or_else(|| {
                self.tools
                    .iter()
                    .find(|(name, tool)| {
                        name.eq_ignore_ascii_case(&call.name) && crate::access::offered(tool)
                    })
                    .map(|(_, tool)| tool.clone())
            });
        let Some(tool) = tool else {
            let mut there = self.tools.iter();
            let there = there.find(|(name, _)| name.eq_ignore_ascii_case(&call.name));
            if let Some(message) = there.and_then(|(_, tool)| crate::access::hidden(tool)) {
                return Precheck::Reject {
                    by: RefusedBy::Mode,
                    message,
                };
            }
            return Precheck::Reject {
                by: RefusedBy::UnknownTool,
                message: crate::tool_args::unknown_tool_message(
                    &call.name,
                    &self.model_tool_names(),
                ),
            };
        };
        let schema = tool.schema_json();
        if !call.arguments.is_object() {
            return Precheck::Reject {
                by: RefusedBy::InvalidArguments,
                message: not_an_object_message(call, schema.as_ref()),
            };
        }
        let mut arguments = call.arguments.clone();
        if let Some(schema) = schema.as_ref() {
            use ish_data_plane::tool_arguments::{COMMON_SPELLINGS, OWN_SPELLINGS};
            let spellings = if tool.takes_every_spelling() {
                OWN_SPELLINGS
            } else {
                COMMON_SPELLINGS
            };
            arguments = crate::tool_args::normalize_arguments(schema, arguments, spellings);
            let checked = if tool.is_unfoldable() {
                crate::tool_args::unfolded_arguments(schema, &arguments)
            } else {
                vec![arguments.clone()]
            };
            for variant in &checked {
                if let Err(message) =
                    crate::tool_args::validate_arguments(&call.name, schema, variant)
                {
                    return Precheck::Reject {
                        by: RefusedBy::InvalidArguments,
                        message,
                    };
                }
            }
        }
        Precheck::Ready {
            canonical_name: tool.name().to_string(),
            tool,
            arguments,
        }
    }

    /// Check every call of a reply and plan their concurrent execution
    ///. `None` when the reply must go through the ordered path.
    pub(crate) fn prepare_batch(
        &self,
        calls: &[ToolCall],
    ) -> Result<Option<PreparedBatch>, CoreRunnerError> {
        use crate::schedule::CallClass;
        if calls.len() < 2 || batching_disabled(&self.config) {
            return Ok(None);
        }
        let mut prepared = Vec::with_capacity(calls.len());
        let mut classes = Vec::with_capacity(calls.len());
        for call in calls {
            match self.precheck_call(call) {
                Precheck::Defer => return Ok(None),
                Precheck::Reject { by, message } => {
                    classes.push(CallClass::Free);
                    prepared.push(PreparedCall::Reject {
                        call: call.clone(),
                        by,
                        message,
                    });
                }
                Precheck::Ready {
                    canonical_name,
                    tool,
                    arguments,
                } => {
                    if tool.raw_handles()
                        || tool.is_unfoldable()
                        || tool
                            .requires_approval()
                            .map_err(CoreRunnerError::ToolExecution)?
                        || tool.return_direct()
                    {
                        return Ok(None);
                    }
                    let serialized = serde_json::to_string(&arguments).unwrap_or_default();
                    // Handles are resolved in the ordered path, where the full data-plane policy applies. (A run
                    // that has secrets takes that path for every call.)
                    if crate::data_plane::holds_data_handle(&arguments) {
                        return Ok(None);
                    }
                    self.config
                        .guardrails
                        .check_typed("tool_input", &serialized)
                        .map_err(CoreRunnerError::GuardrailViolation)?;
                    let path = arguments
                        .get("path")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string);
                    classes.push(match (tool.parallel_safe(), path) {
                        (true, Some(path)) => CallClass::Path {
                            path,
                            // what is not declared read-only may write the path
                            mutates: !tool.declared_read_only(),
                        },
                        (true, None) if tool.read_only() => CallClass::Free,
                        _ => CallClass::Exclusive,
                    });
                    prepared.push(PreparedCall::Run {
                        call: call.clone(),
                        canonical_name,
                        tool,
                        arguments,
                    });
                }
            }
        }
        // a relative and an absolute name of one file are one path
        let folder = prepared.iter().find_map(|call| match call {
            PreparedCall::Run { tool, .. } => tool.workspace(),
            PreparedCall::Reject { .. } => None,
        });
        for (class, call) in classes.iter_mut().zip(&prepared) {
            if let (CallClass::Path { path, .. }, PreparedCall::Run { tool, .. }) = (class, call) {
                *path = path_in_session(tool.as_ref(), &self.config.files, folder.as_deref(), path);
            }
        }
        Ok(Some(PreparedBatch {
            calls: prepared,
            classes,
        }))
    }
}

pub(crate) struct BatchContext<'a, 'b> {
    pub history: &'a mut Vec<ChatMessage>,
    pub source_data: &'a mut HashMap<String, String>,
    pub total_tool_calls: &'a mut usize,
    pub warnings: &'a mut Vec<crate::types::Warning>,
    pub on_event: &'a mut Option<&'b mut (dyn FnMut(crate::types::StreamEvent) + Send)>,
    pub cancellation: Option<&'a CancellationToken>,
    /// Where the whole text of a cut result is kept.
    pub archives: &'a crate::runner::turn_loop::ArchiveStore,
    pub stuck: Option<&'a mut crate::stuck::StuckGuard>,
    /// The run's trace and span: each call (a subagent's run) is recorded under them.
    pub trace_id: &'a str,
    pub run_span_id: &'a str,
}

/// How a batch ended: every call recorded, or the run was cancelled (the calls that finished are
/// recorded; the others get their result when the cancelled result is built).
pub(crate) enum BatchEnd {
    Done,
    Cancelled,
}

/// Split a tool result into its text and its prepared images. An image that
/// cannot be decoded is a tool error (the text says so); a good one is stored
/// as the bytes that will be sent. For a model that takes no images
/// each becomes a note in the text, naming its size and the file of the call.
pub(crate) fn split_tool_parts(
    parts: Vec<MessagePart>,
    policy: &ish_models::images::ImagePolicy,
    arguments: &serde_json::Value,
) -> (String, Vec<MessagePart>) {
    let mut text = crate::types::parts_text(&parts);
    let mut images = Vec::new();
    for part in parts {
        if let MessagePart::Image { media_type, data } = part {
            match ish_models::images::prepare_image(&media_type, &data, policy) {
                Ok((media_type, data)) => images.push(MessagePart::Image { media_type, data }),
                Err(error) => {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&error);
                    return (text, Vec::new());
                }
            }
        }
    }
    if !policy.enabled {
        // (As `image_paths` has it: the file is named where the call returned one image.)
        let path = (images.len() == 1)
            .then(|| ish_models::images::path_argument(arguments))
            .flatten();
        for part in images.drain(..) {
            if let MessagePart::Image { media_type, data } = part {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&ish_models::images::omitted_note(
                    &media_type,
                    &data,
                    path.as_deref(),
                ));
            }
        }
    }
    (text, images)
}

impl CoreRunner {
    /// The `tool_end` event data: the result the model sees, and for a tool that kept the full
    /// output in a file, that file and its contents (the uncapped result). Everything an event
    /// carries out of the core passes the same checks as the model-visible text: the full result
    /// is masked with the run's secret masker and must pass the `tool_output` guardrail, else it
    /// is left out (the path stays, for a host that reads the file itself); with a lifecycle
    /// observer, which can rewrite the result, it is left out too.
    pub(crate) async fn tool_end_data(
        &self,
        name: &str,
        result: &str,
        id: &str,
        output: &RawOutput,
    ) -> serde_json::Value {
        let mut data = serde_json::json!({"name": name, "result": result, "id": id});
        if output.failed {
            data["failed"] = serde_json::json!(true);
        }
        if let Some(path) = &output.path {
            data["raw_output_path"] = serde_json::json!(path.to_string_lossy());
            if !self.config.full_tool_results || self.config.lifecycle_observer.is_some() {
                return data;
            }
            if let Some(full) = read_full_result(path, MAX_FULL_RESULT_BYTES).await {
                let full = match self.config.secret_masker.as_ref() {
                    Some(masker) => masker.mask_with_provenance(&full, name),
                    None => self.hide_result(full),
                };
                if self
                    .config
                    .guardrails
                    .check_typed("tool_output", &full)
                    .is_ok()
                {
                    data["full_result"] = serde_json::json!(full);
                }
            }
        }
        data
    }
}

/// The largest stored output an event carries whole; above it the event has the inline result and
/// the path.
const MAX_FULL_RESULT_BYTES: u64 = 16 * 1024 * 1024;

/// The stored output at `path`, when it is text of at most `limit` bytes.
async fn read_full_result(path: &std::path::Path, limit: u64) -> Option<String> {
    use tokio::io::AsyncReadExt;
    let file = tokio::fs::File::open(path).await.ok()?;
    // One byte more than the limit tells a larger output apart, also one that is still growing.
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).await.ok()?;
    if bytes.len() as u64 > limit {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// What a tool left on disk next to its result text (from `ToolOutput`).
#[derive(Default)]
pub(crate) struct RawOutput {
    pub(crate) path: Option<std::path::PathBuf>,
    /// The call failed (the tool returned an error): its result is the error the model sees.
    pub(crate) failed: bool,
}

enum Executed {
    Called(ToolPartsCompletion),
    Rejected,
}

impl CoreRunner {
    /// Whether a call's result may be stored in the run's registers: a call that names another
    /// worker (`worker_id`) leaves them alone.
    pub(crate) fn register_scope_matches(&self, arguments: &serde_json::Value) -> bool {
        let arg_worker = arguments
            .get("worker_id")
            .and_then(serde_json::Value::as_i64);
        match (self.config.worker_id, arg_worker) {
            (Some(run_worker), Some(arg_worker)) => run_worker == arg_worker,
            (Some(_), None) | (None, None) => true,
            (None, Some(_)) => false,
        }
    }

    /// Publish a call's masked result to the run's context store (both execution paths), after
    /// its output guardrails and staged acceptance passed.
    pub(crate) fn publish_tool_result(
        &self,
        tool_name: &str,
        masked: &str,
    ) -> Result<(), CoreRunnerError> {
        if tool_name == "task"
            || self
                .config
                .context_publish_excluded_tools
                .iter()
                .any(|name| name == tool_name)
        {
            return Ok(());
        }
        if let Some(context) = &self.config.context_store {
            context
                .set_with_occ(
                    tool_name,
                    serde_json::Value::String(masked.to_string()),
                    &self.config.agent_name,
                    "",
                    None,
                    None,
                )
                .map_err(|error| {
                    CoreRunnerError::ToolExecution(format!(
                        "ContextStore publication failed for tool '{tool_name}': {error}"
                    ))
                })?;
        }
        Ok(())
    }

    /// Run the calls of one reply concurrently where their classes allow and record
    /// their results in the model's call order, each as soon as it and the calls before it have ended. A call is told as
    /// started when it begins. Each call goes through
    /// [`call_tool_parts_with_cancellation`] with the run's token, registers and trace, exactly as
    /// a call of the ordered path: once the token fires no call starts, an interruptible call
    /// stops, and a call that must not be interrupted gets its grace.
    pub(crate) async fn execute_batch(
        &self,
        batch: PreparedBatch,
        mut ctx: BatchContext<'_, '_>,
    ) -> Result<BatchEnd, CoreRunnerError> {
        let PreparedBatch { calls, classes } = batch;
        let limits = self.model.resolved_limits();
        let image_policy = ish_models::images::ImagePolicy::new(limits.images, limits.image_limits);
        let scopes: Vec<Option<crate::subagents::CallScope>> = calls
            .iter()
            .map(|item| match item {
                PreparedCall::Run { call, .. } => Some(crate::subagents::CallScope::among(
                    call.id.clone(),
                    calls.len(),
                )),
                PreparedCall::Reject { .. } => None,
            })
            .collect();
        // Every call of the batch sees the registers as they were before it.
        let registers = ctx.source_data.clone();
        let cancellation = ctx.cancellation;
        let (trace_id, run_span_id) = (ctx.trace_id, ctx.run_span_id);
        let mut schedule = crate::schedule::Schedule::new(&classes, |index| {
            let work = match &calls[index] {
                PreparedCall::Run {
                    tool, arguments, ..
                } => Some((tool.clone(), arguments.clone())),
                PreparedCall::Reject { .. } => None,
            };
            let scope = scopes[index].clone();
            let registers = &registers;
            async move {
                match (work, scope) {
                    (Some((tool, arguments)), Some(scope)) => Executed::Called(
                        crate::subagents::CURRENT_CALL
                            .scope(
                                scope,
                                call_tool_parts_live(
                                    tool,
                                    arguments,
                                    Some(registers),
                                    cancellation,
                                    Some(trace_id),
                                    Some(run_span_id),
                                ),
                            )
                            .await,
                    ),
                    _ => Executed::Rejected,
                }
            }
        });
        let mut results: Vec<Option<Executed>> = calls.iter().map(|_| None).collect();
        // The calls before it are committed.
        let mut next = 0;
        let mut cancelled = false;
        let mut failed = None;
        loop {
            if failed.is_some() || cancellation.is_some_and(CancellationToken::is_cancelled) {
                schedule.stop_starting();
            }
            let Some(step) = schedule.next().await else {
                break;
            };
            let (index, result) = match step {
                Step::Started(index) => {
                    if let Some(callback) = ctx.on_event.as_deref_mut() {
                        let (call, arguments) = match &calls[index] {
                            PreparedCall::Run {
                                call, arguments, ..
                            } => (call, arguments),
                            PreparedCall::Reject { call, .. } => (call, &call.arguments),
                        };
                        emit_start(callback, call, arguments);
                    }
                    continue;
                }
                Step::Ended(index, result) => (index, result),
            };
            results[index] = Some(result);
            // In the model's call order: each call that ended, once those before it are committed.
            while failed.is_none() {
                let Some(result) = results.get_mut(next).and_then(Option::take) else {
                    break;
                };
                let commit = self.commit(
                    &calls[next],
                    result,
                    scopes[next].as_ref(),
                    &mut ctx,
                    &image_policy,
                    &mut cancelled,
                );
                failed = schedule.beside(commit).await.err();
                next += 1;
            }
        }
        // Behind a call that never started: the run was cancelled.
        while failed.is_none() && next < calls.len() {
            match results[next].take() {
                Some(result) => {
                    let scope = scopes[next].as_ref();
                    failed = self
                        .commit(
                            &calls[next],
                            result,
                            scope,
                            &mut ctx,
                            &image_policy,
                            &mut cancelled,
                        )
                        .await
                        .err();
                }
                None => cancelled = true,
            }
            next += 1;
        }
        if let Some(error) = failed {
            finish_unrecorded(&calls[next..], &results[next..]).await;
            return Err(error);
        }

        if cancelled || cancellation.is_some_and(CancellationToken::is_cancelled) {
            return Ok(BatchEnd::Cancelled);
        }
        Ok(BatchEnd::Done)
    }

    /// Record the result of one call: checked and masked, then kept, told and added to the history. One block, so that
    /// nothing of a result is shown before it is masked and checked.
    async fn commit(
        &self,
        item: &PreparedCall,
        result: Executed,
        scope: Option<&crate::subagents::CallScope>,
        ctx: &mut BatchContext<'_, '_>,
        image_policy: &ish_models::images::ImagePolicy,
        cancelled: &mut bool,
    ) -> Result<(), CoreRunnerError> {
        // Counted like the calls that run one by one: a call the cancel kept from starting
        // is not a call of the run.
        let counts = match (item, &result) {
            (PreparedCall::Reject { .. }, _) => !*cancelled,
            (_, Executed::Called(ToolPartsCompletion::Cancelled { started })) => *started,
            _ => true,
        };
        *ctx.total_tool_calls += usize::from(counts);
        let (call, canonical_name, tool, arguments) = match item {
            PreparedCall::Reject { call, by, message } => {
                let mut message = message.clone();
                if let Some(callback) = ctx.on_event.as_deref_mut() {
                    emit_refused_end(callback, call, *by, &message);
                }
                if let Some(guard) = ctx.stuck.as_deref_mut() {
                    guard.answer(&call.name, &call.arguments, &mut message);
                }
                ctx.history.push(ChatMessage::tool(
                    message,
                    call.id.clone(),
                    Some(call.name.clone()),
                ));
                return Ok(());
            }
            PreparedCall::Run {
                call,
                canonical_name,
                tool,
                arguments,
            } => (call, canonical_name, tool, arguments),
        };
        let result = match result {
            Executed::Called(ToolPartsCompletion::Completed(result)) => result,
            Executed::Called(ToolPartsCompletion::Cancelled { started }) => {
                if started {
                    let _ = tool.finish_tool_output(false).await;
                }
                *cancelled = true;
                return Ok(());
            }
            Executed::Rejected => return Ok(()),
        };
        let mut image_parts: Vec<MessagePart> = Vec::new();
        let mut raw_output = RawOutput::default();
        let raw_observation = match result.map_err(ToolCallError::strip_recoverable) {
            Ok(output) => {
                raw_output.path = output.raw_output_path.clone();
                crate::runner::turn_loop::emit_tool_warnings(
                    ctx.on_event,
                    ctx.warnings,
                    output.warnings.clone(),
                );
                let (text, images) = split_tool_parts(output.parts, image_policy, arguments);
                image_parts = images;
                text
            }
            Err(ToolCallError::Fatal(error)) => {
                let _ = tool.finish_tool_output(false).await;
                return Err(CoreRunnerError::fatal_tool(error));
            }
            Err(ToolCallError::Recoverable(error) | ToolCallError::NotStarted(error)) => {
                raw_output.failed = true;
                self.log_tool_failure(ctx.trace_id, &call.name).await;
                format!("Error executing tool '{}': {error}", call.name)
            }
            Err(ToolCallError::RecoverableObservation(observation)) => {
                raw_output.failed = true;
                self.log_tool_failure(ctx.trace_id, &call.name).await;
                observation
            }
        };

        let masked_observation = if let Some(masker) = self.config.secret_masker.as_ref() {
            masker.mask_with_provenance(&raw_observation, canonical_name)
        } else {
            raw_observation
        };
        if let Err(details) = self
            .config
            .guardrails
            .check_typed("tool_output", &masked_observation)
        {
            let _ = tool.finish_tool_output(false).await;
            return Err(CoreRunnerError::GuardrailViolation(details));
        }
        if let Err(error) = tool.finish_tool_output(true).await {
            return Err(CoreRunnerError::fatal_tool(error));
        }
        self.publish_tool_result(&call.name, &masked_observation)?;
        if self.register_scope_matches(arguments) {
            ctx.source_data
                .insert(call.name.clone(), masked_observation.clone());
        }

        let whole = ctx.stuck.is_some().then(|| masked_observation.clone());
        let mut final_observation = self.cap_tool_result(
            tool.as_ref(),
            &call.name,
            masked_observation,
            ctx.archives,
            ctx.source_data,
        );
        if let (Some(guard), Some(whole)) = (ctx.stuck.as_deref_mut(), whole) {
            guard.answer_cut(canonical_name, arguments, &whole, &mut final_observation);
        }

        if let (Some(callback), Some(scope)) = (ctx.on_event.as_deref_mut(), scope) {
            for event in scope.subagent_events() {
                callback(event);
            }
        }
        if ctx.on_event.is_some() {
            let data = self
                .tool_end_data(canonical_name, &final_observation, &call.id, &raw_output)
                .await;
            if let Some(callback) = ctx.on_event.as_deref_mut() {
                callback(crate::types::StreamEvent {
                    event_type: "tool_end".to_string(),
                    data,
                    ..Default::default()
                });
            }
        }
        if image_parts.is_empty() {
            ctx.history.push(ChatMessage::tool(
                final_observation,
                call.id.clone(),
                Some(call.name.clone()),
            ));
        } else {
            let mut parts = vec![MessagePart::text(final_observation)];
            parts.extend(image_parts);
            ctx.history.push(ChatMessage::tool_parts(
                parts,
                call.id.clone(),
                Some(call.name.clone()),
            ));
        }
        Ok(())
    }

    /// One span of its own for a tool call that failed.
    pub(crate) async fn log_tool_failure(&self, trace_id: &str, name: &str) {
        if let Some(wal) = self.config.wal_logger.as_ref() {
            let wal = wal.clone();
            let trace_id = trace_id.to_string();
            let name = name.to_string();
            let _ = run_sqlite_blocking("log tool failure", move || {
                let span_id = format!("{:016x}", uuid::Uuid::new_v4().as_u128() as u64);
                let output = r#"{"status":"error"}"#;
                wal.log_span(&span_id, &trace_id, &name, "tool", Some(output), 0.0)
                    .map_err(|error| error.to_string())
            })
            .await;
        }
    }
}

/// A batch that fails at one call: every later call that ran gets its output finished unpublished.
async fn finish_unrecorded(calls: &[PreparedCall], results: &[Option<Executed>]) {
    for (item, result) in calls.iter().zip(results) {
        let started = match result {
            Some(Executed::Called(ToolPartsCompletion::Completed(_))) => true,
            Some(Executed::Called(ToolPartsCompletion::Cancelled { started })) => *started,
            Some(Executed::Rejected) | None => false,
        };
        if let (PreparedCall::Run { tool, .. }, true) = (item, started) {
            let _ = tool.finish_tool_output(false).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct AsyncPolicy;

    #[async_trait::async_trait]
    impl ish_data_plane::permissions::AsyncDataPlaneAccessControl for AsyncPolicy {
        async fn check_access(
            &self,
            _calling_agent: &str,
            _source_tool: &str,
            _target_tool: &str,
            _payload_length: usize,
        ) -> Result<bool, String> {
            Ok(false)
        }
    }

    /// Only the state says that nothing of a call ran: a tool that ran and failed with the same words has started.
    #[test]
    fn a_failure_that_only_reads_like_a_call_that_never_started_counts_as_started() {
        struct Named;
        #[async_trait::async_trait]
        impl ToolBackend for Named {
            fn name(&self) -> &str {
                "write"
            }
            fn description(&self) -> &str {
                ""
            }
            async fn call(&self, _: serde_json::Value) -> Result<String, String> {
                Ok(String::new())
            }
        }
        let started = |error| match finished_through_cancel(&Named, Some(Err(error))) {
            ToolPartsCompletion::Cancelled { started } => started,
            ToolPartsCompletion::Completed(_) => panic!("the call was cancelled"),
        };
        let text = || CANCELLED_BEFORE_START.to_owned();
        assert!(started(ToolCallError::Recoverable(text())));
        assert!(started(ToolCallError::Fatal(text())));
        assert!(!started(ToolCallError::NotStarted(text())));
    }

    #[test]
    fn async_policy_disables_batching() {
        let mut config = RunnerConfig::default();
        assert!(!batching_disabled(&config));
        config.async_data_plane_access_control = Some(Arc::new(AsyncPolicy));
        assert!(batching_disabled(&config));
    }

    /// `tool_end.full_result` is the raw output kept on disk: it leaves the core only masked, and
    /// only when the output guardrail lets it.
    #[tokio::test]
    async fn the_full_result_of_an_event_is_masked_and_guarded_like_the_models_text() {
        use crate::permissions::SecretMasker;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("output.txt");
        std::fs::write(&path, "head sk-very-private-value tail").unwrap();
        let output = super::RawOutput {
            path: Some(path),
            ..Default::default()
        };
        let runner = |guardrails, full_tool_results| {
            let model = crate::runner::turn_loop::usage_test_support::Script::new(Vec::new());
            crate::CoreRunner::with_config(
                std::sync::Arc::new(model),
                Vec::new(),
                1,
                crate::barrier::ArtifactBarrierConfig::default(),
                crate::RunnerConfig {
                    secret_masker: Some(SecretMasker::new(vec!["sk-very-private-value".into()])),
                    guardrails,
                    full_tool_results,
                    ..crate::RunnerConfig::default()
                },
            )
        };
        let data = runner(crate::config::GuardrailStages::default(), true)
            .tool_end_data("bash", "short", "c1", &output)
            .await;
        let full = data["full_result"]
            .as_str()
            .expect("the full output is sent");
        assert!(
            full.starts_with("head ") && full.ends_with(" tail"),
            "{full}"
        );
        assert!(!full.contains("sk-very-private-value"), "{full}");

        let blocked = crate::config::GuardrailStages {
            tool_output: vec![crate::interceptors::GuardrailChecker::new(
                vec!["tail".into()],
                vec![],
            )],
            ..Default::default()
        };
        let data = runner(blocked, true)
            .tool_end_data("bash", "short", "c1", &output)
            .await;
        assert!(data.get("full_result").is_none(), "{data}");
        assert_eq!(data["result"], "short");

        // Nobody asked for it: the file is not read, the event names it.
        let data = runner(crate::config::GuardrailStages::default(), false)
            .tool_end_data("bash", "short", "c1", &output)
            .await;
        assert!(data.get("full_result").is_none(), "{data}");
        assert!(data["raw_output_path"].is_string());
        assert!(data.get("failed").is_none(), "{data}");

        // A failed call says so, also when its stored output is only named.
        let failed = super::RawOutput {
            failed: true,
            ..output
        };
        let data = runner(crate::config::GuardrailStages::default(), false)
            .tool_end_data("bash", "short", "c1", &failed)
            .await;
        assert_eq!(data["failed"], true);
        assert!(data["raw_output_path"].is_string());
    }

    #[tokio::test]
    async fn a_stored_output_over_the_limit_is_not_read_into_an_event() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("output.txt");
        std::fs::write(&path, "12345678").unwrap();
        assert_eq!(super::read_full_result(&path, 7).await, None);
        assert_eq!(
            super::read_full_result(&path, 8).await.as_deref(),
            Some("12345678")
        );
    }

    mod batch_calls {
        use crate::history_shape::{check_tool_pairing, UNFINISHED_CALL_RESULT};
        use crate::runner::turn_loop::usage_test_support::{call, response, Script};
        use crate::types::{AgentResult, StopReason};
        use crate::{CoreRunner, RunnerConfig, ToolBackend, ToolCallContext, ToolCallError};
        use ish_data_plane::tool_backend::{PreparedToolInvocation, ToolOutput};
        use parking_lot::Mutex;
        use serde_json::{json, Value};
        use std::collections::HashMap;
        use std::sync::Arc;
        use std::time::Duration;
        use tokio_util::sync::CancellationToken;

        const BOUND: Duration = Duration::from_secs(30);

        /// What a probe does once it runs.
        #[derive(Clone, Copy, PartialEq)]
        enum Behaviour {
            /// Records its context and returns at once.
            Record,
            /// Starts a "command" on a thread that ends only when it sees the run's token
            /// through the call's context (as a sandbox command does).
            Command,
            /// Must not be interrupted: it finishes (with "written") once the run is cancelled.
            FinishesAfterCancel,
            /// The same, invoked in stages.
            StagedFinishesAfterCancel,
            /// A staged host call whose invocation never returns.
            StagedHang,
            /// May be interrupted, and returns in the very poll in which it cancels the run.
            CancelsAndReturns,
            /// The same, invoked in stages.
            StagedCancelsAndReturns,
        }

        /// The trace id, the parent span id and the seeded register a call got.
        type SeenContext = (Option<String>, Option<String>, Option<String>);

        struct Probe {
            behaviour: Behaviour,
            /// The run's token, which the probe cancels when it starts (all but `Record`).
            run_token: CancellationToken,
            log: Arc<Mutex<Vec<String>>>,
            contexts: Arc<Mutex<Vec<SeenContext>>>,
            command_ended: Arc<tokio::sync::Notify>,
        }

        impl Probe {
            fn new(behaviour: Behaviour, run_token: &CancellationToken) -> Arc<Self> {
                Arc::new(Self {
                    behaviour,
                    run_token: run_token.clone(),
                    log: Arc::new(Mutex::new(Vec::new())),
                    contexts: Arc::new(Mutex::new(Vec::new())),
                    command_ended: Arc::new(tokio::sync::Notify::new()),
                })
            }
        }

        #[async_trait::async_trait]
        impl ToolBackend for Probe {
            fn name(&self) -> &str {
                "probe"
            }
            fn description(&self) -> &str {
                "probe"
            }
            fn schema_json(&self) -> Option<Value> {
                Some(json!({"type": "object", "properties": {}}))
            }
            async fn call(&self, _arguments: Value) -> Result<String, String> {
                self.log.lock().push("call".into());
                Ok("plain call".into())
            }
            fn cancellation_interrupts_in_flight(&self) -> bool {
                !matches!(
                    self.behaviour,
                    Behaviour::FinishesAfterCancel | Behaviour::StagedFinishesAfterCancel
                )
            }
            fn uses_staged_invocation(&self) -> bool {
                matches!(
                    self.behaviour,
                    Behaviour::StagedHang
                        | Behaviour::StagedFinishesAfterCancel
                        | Behaviour::StagedCancelsAndReturns
                )
            }
            async fn call_parts(
                &self,
                _arguments: Value,
                context: ToolCallContext<'_>,
            ) -> Result<ToolOutput, ToolCallError> {
                self.log.lock().push("start".into());
                self.contexts.lock().push((
                    context.trace_id.map(str::to_string),
                    context.parent_span_id.map(str::to_string),
                    context
                        .source_data
                        .and_then(|data| data.get("seed").cloned()),
                ));
                match self.behaviour {
                    Behaviour::Record
                    | Behaviour::StagedHang
                    | Behaviour::StagedFinishesAfterCancel
                    | Behaviour::StagedCancelsAndReturns => Ok(ToolOutput::text("recorded")),
                    Behaviour::CancelsAndReturns => {
                        self.run_token.cancel();
                        Ok(ToolOutput::text("just in time"))
                    }
                    Behaviour::Command => {
                        let token = context.cancellation.cloned();
                        let ended = self.command_ended.clone();
                        let (done, wait) = tokio::sync::oneshot::channel();
                        std::thread::spawn(move || {
                            // The command runs until the token it was given fires (a command
                            // given no token runs to its own end, well after the test's bound).
                            let deadline = std::time::Instant::now() + 2 * BOUND;
                            while std::time::Instant::now() < deadline {
                                if token.as_ref().is_some_and(CancellationToken::is_cancelled) {
                                    ended.notify_one();
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(5));
                            }
                            let _ = done.send(());
                        });
                        self.run_token.cancel();
                        let _ = wait.await;
                        Ok(ToolOutput::text("command output"))
                    }
                    Behaviour::FinishesAfterCancel => {
                        self.run_token.cancel();
                        // The host gets the cancel notice and returns what it did.
                        self.run_token.cancelled().await;
                        self.log.lock().push("returned".into());
                        Ok(ToolOutput::text("written"))
                    }
                }
            }
            async fn prepare_invocation(
                &self,
                arguments: Value,
            ) -> Result<PreparedToolInvocation, ToolCallError> {
                self.log.lock().push("prepare".into());
                Ok(PreparedToolInvocation {
                    arguments,
                    adapter_token: None,
                })
            }
            async fn invoke_prepared(
                &self,
                _invocation: &PreparedToolInvocation,
            ) -> Result<String, ToolCallError> {
                self.log.lock().push("invoke".into());
                self.run_token.cancel();
                if self.behaviour == Behaviour::StagedCancelsAndReturns {
                    return Ok("just in time".into());
                }
                if self.behaviour == Behaviour::StagedFinishesAfterCancel {
                    self.run_token.cancelled().await;
                    return Ok("written in stages".into());
                }
                std::future::pending::<()>().await;
                unreachable!()
            }
            async fn discard_invocation(&self, _invocation: &PreparedToolInvocation) {
                self.log.lock().push("discard".into());
            }
            async fn finish_tool_output(&self, publish: bool) -> Result<(), String> {
                self.log.lock().push(format!("finish {publish}"));
                Ok(())
            }
        }

        async fn run_two_calls(probe: Arc<Probe>, token: CancellationToken) -> AgentResult {
            let script = Arc::new(Script::new(vec![
                Ok(response(
                    None,
                    vec![
                        call("c1", "probe", json!({})),
                        call("c2", "probe", json!({})),
                    ],
                    1,
                    1,
                    0,
                )),
                Ok(response(Some("done"), Vec::new(), 1, 1, 0)),
            ]));
            let core = CoreRunner::with_config(
                script,
                vec![probe as Arc<dyn ToolBackend>],
                5,
                crate::barrier::ArtifactBarrierConfig::default(),
                RunnerConfig::default(),
            );
            let mut registers = HashMap::new();
            registers.insert("seed".to_string(), "parent data".to_string());
            tokio::time::timeout(
                BOUND,
                core.run_with_source_data_cancellable(
                    "trace-batch".into(),
                    None,
                    "go".into(),
                    registers,
                    Some(token),
                ),
            )
            .await
            .expect("the run ended within the bound")
            .unwrap()
        }

        fn result_of(result: &AgentResult, id: &str) -> String {
            check_tool_pairing(&result.history).unwrap();
            result
                .history
                .iter()
                .find(|message| message.tool_call_id.as_deref() == Some(id))
                .map(|message| message.text())
                .unwrap()
        }

        #[tokio::test]
        async fn a_cancel_during_two_commands_ends_the_running_one_and_starts_no_other() {
            let token = CancellationToken::new();
            let probe = Probe::new(Behaviour::Command, &token);
            let result = run_two_calls(probe.clone(), token).await;
            assert_eq!(result.stop_reason, StopReason::Cancelled);
            // The command was handed the run's token and ends at the cancel.
            tokio::time::timeout(BOUND, probe.command_ended.notified())
                .await
                .expect("the running command saw the cancel");
            assert_eq!(*probe.log.lock(), vec!["start", "finish false"]);
            assert_eq!(result_of(&result, "c2"), UNFINISHED_CALL_RESULT);
        }

        #[tokio::test]
        async fn a_staged_call_cancelled_in_a_batch_is_discarded_and_the_next_never_starts() {
            let token = CancellationToken::new();
            let probe = Probe::new(Behaviour::StagedHang, &token);
            let result = run_two_calls(probe.clone(), token).await;
            assert_eq!(result.stop_reason, StopReason::Cancelled);
            assert_eq!(
                *probe.log.lock(),
                vec!["prepare", "invoke", "discard", "finish false"]
            );
            assert_eq!(result_of(&result, "c1"), UNFINISHED_CALL_RESULT);
            assert_eq!(result_of(&result, "c2"), UNFINISHED_CALL_RESULT);
        }

        /// The model is told that the call may have done its work.
        fn assert_told_it_may_have_run(result: &AgentResult) {
            assert_eq!(result.stop_reason, StopReason::Cancelled);
            assert_eq!(result_of(result, "c1"), UNFINISHED_CALL_RESULT);
            assert!(UNFINISHED_CALL_RESULT.contains("may have run in part or in full"));
        }

        #[tokio::test]
        async fn a_cancel_wins_over_a_call_that_returns_at_the_same_moment() {
            let token = CancellationToken::new();
            let probe = Probe::new(Behaviour::CancelsAndReturns, &token);
            let result = run_two_calls(probe.clone(), token).await;
            assert_told_it_may_have_run(&result);
            assert_eq!(*probe.log.lock(), vec!["start", "finish false"]);
        }

        #[tokio::test]
        async fn a_cancel_wins_over_a_staged_call_that_returns_at_the_same_moment() {
            let token = CancellationToken::new();
            let probe = Probe::new(Behaviour::StagedCancelsAndReturns, &token);
            let result = run_two_calls(probe.clone(), token).await;
            assert_told_it_may_have_run(&result);
            let expected = vec!["prepare", "invoke", "discard", "finish false"];
            assert_eq!(*probe.log.lock(), expected);
        }

        #[tokio::test]
        async fn a_call_that_must_not_be_interrupted_gets_its_grace_in_a_batch() {
            let token = CancellationToken::new();
            let probe = Probe::new(Behaviour::FinishesAfterCancel, &token);
            let result = run_two_calls(probe.clone(), token).await;
            assert_eq!(result.stop_reason, StopReason::Cancelled);
            assert_eq!(*probe.log.lock(), vec!["start", "returned", "finish true"]);
            assert_eq!(result_of(&result, "c1"), "written");
            assert_eq!(result_of(&result, "c2"), UNFINISHED_CALL_RESULT);
            assert_eq!(
                result.tool_calls_count, 1,
                "the call that never started is not counted"
            );
        }

        #[tokio::test]
        async fn a_staged_call_that_finishes_after_the_cancel_keeps_its_result() {
            let token = CancellationToken::new();
            let probe = Probe::new(Behaviour::StagedFinishesAfterCancel, &token);
            let result = run_two_calls(probe.clone(), token).await;
            assert_eq!(result.stop_reason, StopReason::Cancelled);
            assert_eq!(*probe.log.lock(), vec!["prepare", "invoke", "finish true"]);
            assert_eq!(result_of(&result, "c1"), "written in stages");
            assert_eq!(result_of(&result, "c2"), UNFINISHED_CALL_RESULT);
        }

        /// A staged tool that says in `log` which stages ran and which call was discarded.
        #[derive(Default)]
        struct Staged {
            /// Waits for [`Staged::waiting`]'s answer in this stage: it never returns.
            hangs: &'static str,
            /// Fails in this stage.
            fails: &'static str,
            /// Cancels the run in this stage.
            cancels: &'static str,
            interrupts: bool,
            /// The discard takes until [`Staged::release`].
            slow_discard: bool,
            run_token: CancellationToken,
            log: Mutex<Vec<String>>,
            waiting: tokio::sync::Notify,
            release: tokio::sync::Notify,
            done: tokio::sync::Notify,
        }

        impl Staged {
            async fn stage(&self, stage: &'static str) -> Result<(), ToolCallError> {
                self.log.lock().push(stage.into());
                if self.cancels == stage {
                    self.run_token.cancel();
                }
                if self.hangs == stage {
                    self.waiting.notify_one();
                    std::future::pending::<()>().await;
                }
                match self.fails == stage {
                    true => Err(ToolCallError::Recoverable(format!("{stage} failed"))),
                    false => Ok(()),
                }
            }
        }

        #[async_trait::async_trait]
        impl ToolBackend for Staged {
            fn name(&self) -> &str {
                "staged"
            }
            fn description(&self) -> &str {
                "staged"
            }
            fn uses_staged_invocation(&self) -> bool {
                true
            }
            fn cancellation_interrupts_in_flight(&self) -> bool {
                self.interrupts
            }
            async fn call(&self, _arguments: Value) -> Result<String, String> {
                Err("staged".into())
            }
            async fn before_invocation(
                &self,
                _invocation: &PreparedToolInvocation,
            ) -> Result<(), ToolCallError> {
                self.stage("before").await
            }
            async fn invoke_prepared(
                &self,
                _invocation: &PreparedToolInvocation,
            ) -> Result<String, ToolCallError> {
                self.stage("invoke").await?;
                Ok("ran".into())
            }
            async fn discard_invocation(&self, _invocation: &PreparedToolInvocation) {
                let call = crate::subagents::CURRENT_CALL
                    .try_with(|scope| scope.call_id.clone())
                    .unwrap_or_default();
                self.log.lock().push(format!("discard {call}"));
                if self.slow_discard {
                    self.waiting.notify_one();
                    self.release.notified().await;
                }
                self.log.lock().push("discarded".into());
                self.done.notify_one();
            }
        }

        /// Call `tool` as the call `c1` of a run with its token.
        async fn run_staged(tool: Arc<Staged>) -> crate::runner::batch::ToolCallCompletion {
            let token = tool.run_token.clone();
            crate::subagents::CURRENT_CALL
                .scope(
                    crate::subagents::CallScope::among(String::from("c1"), 1),
                    async {
                        crate::runner::batch::call_tool_with_cancellation(
                            tool,
                            json!({}),
                            None,
                            Some(&token),
                            None,
                            None,
                        )
                        .await
                    },
                )
                .await
        }

        /// The discard ran to its end, once.
        async fn assert_discarded_once(tool: &Staged, stages: &[&str]) {
            tokio::time::timeout(BOUND, tool.done.notified())
                .await
                .expect("the invocation is discarded");
            tokio::task::yield_now().await;
            let mut expected = stages.to_vec();
            expected.extend(["discard c1", "discarded"]);
            assert_eq!(*tool.log.lock(), expected);
        }

        #[tokio::test]
        async fn a_cancel_before_the_invoke_of_a_staged_call_discards_it() {
            let tool = Arc::new(Staged {
                cancels: "before",
                interrupts: true,
                ..Default::default()
            });
            run_staged(tool.clone()).await;
            assert_discarded_once(&tool, &["before"]).await;
        }

        #[tokio::test]
        async fn a_staged_call_that_fails_after_a_cancel_is_discarded_once() {
            for stage in ["before", "invoke"] {
                let tool = Arc::new(Staged {
                    cancels: stage,
                    fails: stage,
                    ..Default::default()
                });
                run_staged(tool.clone()).await;
                let stages = ["before", "invoke"];
                let ran = if stage == "before" { 1 } else { 2 };
                assert_discarded_once(&tool, &stages[..ran]).await;
            }
        }

        #[tokio::test]
        async fn a_dropped_staged_call_is_discarded() {
            for interrupts in [true, false] {
                let tool = Arc::new(Staged {
                    hangs: "invoke",
                    interrupts,
                    ..Default::default()
                });
                let call = tokio::spawn(run_staged(tool.clone()));
                tool.waiting.notified().await;
                call.abort();
                assert_discarded_once(&tool, &["before", "invoke"]).await;
            }
        }

        /// The discard of a failed call is under way when the run is cancelled, or the call
        /// dropped: it goes on, and is not called again.
        #[tokio::test]
        async fn a_discard_under_way_is_neither_cut_off_nor_repeated() {
            let ways = [(true, false), (true, true), (false, false), (false, true)];
            for (interrupts, dropped) in ways {
                let tool = Arc::new(Staged {
                    fails: "invoke",
                    interrupts,
                    slow_discard: true,
                    ..Default::default()
                });
                let mut call = tokio::spawn(run_staged(tool.clone()));
                tool.waiting.notified().await;
                if dropped {
                    call.abort();
                } else {
                    tool.run_token.cancel();
                }
                tokio::task::yield_now().await;
                // A cancel does not wait for good for the discard of a call that is not interrupted.
                if !interrupts && !dropped {
                    let ended = tokio::time::timeout(Duration::from_secs(30), &mut call).await;
                    ended.expect("the call still waits").unwrap();
                }
                tool.release.notify_one();
                assert_discarded_once(&tool, &["before", "invoke"]).await;
            }
        }

        #[tokio::test]
        async fn batch_calls_get_the_runs_trace_span_and_registers() {
            let token = CancellationToken::new();
            let probe = Probe::new(Behaviour::Record, &token);
            let result = run_two_calls(probe.clone(), token).await;
            assert_eq!(result.stop_reason, StopReason::EndTurn);
            let contexts = probe.contexts.lock().clone();
            assert_eq!(contexts.len(), 2);
            for (trace_id, parent_span_id, seed) in contexts {
                assert_eq!(trace_id.as_deref(), Some("trace-batch"));
                assert!(parent_span_id.is_some_and(|span| !span.is_empty()));
                assert_eq!(seed.as_deref(), Some("parent data"));
            }
            assert_eq!(result_of(&result, "c1"), "recorded");
        }
    }
}
