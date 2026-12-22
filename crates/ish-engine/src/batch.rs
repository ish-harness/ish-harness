use super::*;
use crate::types::MessagePart;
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
    Reject { call: ToolCall, message: String },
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
    Cancelled,
}

fn read_only_batching_disabled(config: &RunnerConfig) -> bool {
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
        ToolPartsCompletion::Cancelled => ToolCallCompletion::Cancelled,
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
        Some(Ok(_)) => false,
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

pub(crate) async fn call_tool_parts_with_cancellation(
    tool: Arc<dyn ToolBackend>,
    arguments: serde_json::Value,
    source_data: Option<&HashMap<String, String>>,
    cancellation: Option<&CancellationToken>,
    trace_id: Option<&str>,
    parent_span_id: Option<&str>,
) -> ToolPartsCompletion {
    if cancellation.is_some_and(CancellationToken::is_cancelled) {
        return ToolPartsCompletion::Cancelled;
    }
    if tool.uses_staged_invocation() {
        let invocation = match tool.prepare_invocation(arguments).await {
            Ok(invocation) => invocation,
            Err(error) => return ToolPartsCompletion::Completed(Err(error)),
        };
        if cancellation.is_some_and(CancellationToken::is_cancelled) {
            tool.discard_invocation(&invocation).await;
            return ToolPartsCompletion::Cancelled;
        }
        let call = async {
            if let Err(error) = tool.normalize_invocation(&invocation).await {
                tool.discard_invocation(&invocation).await;
                return Err(error);
            }
            if let Err(error) = tool.before_invocation(&invocation).await {
                tool.discard_invocation(&invocation).await;
                return Err(error);
            }
            if cancellation.is_some_and(CancellationToken::is_cancelled) {
                return Err(ToolCallError::Fatal(
                    "StreamCancelled: execution cancelled".to_string(),
                ));
            }
            match tool.invoke_prepared(&invocation).await {
                Ok(result) => match tool.after_invocation(&invocation, result).await {
                    Ok(output) => Ok(output),
                    Err(error) => {
                        tool.discard_invocation(&invocation).await;
                        Err(error)
                    }
                },
                Err(error) => {
                    tool.discard_invocation(&invocation).await;
                    Err(error)
                }
            }
        };
        if tool.cancellation_interrupts_in_flight() {
            if let Some(cancellation) = cancellation {
                return tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {
                        tool.discard_invocation(&invocation).await;
                        ToolPartsCompletion::Cancelled
                    }
                    result = call => ToolPartsCompletion::Completed(result.map(text_parts)),
                };
            }
        }
        let result = await_through_cancel(call, cancellation)
            .await
            .map(|result| result.map(text_parts));
        if cancellation.is_some_and(CancellationToken::is_cancelled) {
            if let Some(abandoned) = after_cancel(tool.as_ref(), result) {
                // The host never returned: no stage of it is called again.
                return abandoned;
            }
            tool.discard_invocation(&invocation).await;
            ToolPartsCompletion::Cancelled
        } else {
            match result {
                Some(result) => ToolPartsCompletion::Completed(result),
                None => ToolPartsCompletion::Cancelled,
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
                    _ = cancellation.cancelled() => ToolPartsCompletion::Cancelled,
                    result = call => ToolPartsCompletion::Completed(result),
                }
            } else {
                ToolPartsCompletion::Completed(call.await)
            }
        } else {
            let result = await_through_cancel(call, cancellation).await;
            if cancellation.is_some_and(CancellationToken::is_cancelled) {
                after_cancel(tool.as_ref(), result).unwrap_or(ToolPartsCompletion::Cancelled)
            } else {
                match result {
                    Some(result) => ToolPartsCompletion::Completed(result),
                    None => ToolPartsCompletion::Cancelled,
                }
            }
        }
    }
}

/// Result of checking one model-written call against the tools mounted.
pub(crate) enum Precheck {
    Ready {
        canonical_name: String,
        tool: Arc<dyn ToolBackend>,
        arguments: serde_json::Value,
    },
    Reject(String),
    /// Not one of the model-visible tools (the context archive reader):
    /// leave it to the ordered path.
    Defer,
}

impl CoreRunner {
    /// Names of the tools the model can call, sorted.
    pub(crate) fn model_tool_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .tools
            .values()
            .filter(|tool| tool.exposed_to_model() && tool.available_to_model())
            .map(|tool| tool.name().to_string())
            .collect();
        names.sort();
        names
    }

    /// Resolve the tool, accept the argument-name variants models emit,
    /// and check the arguments against the tool's schema (plan A.2).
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
            .filter(|tool| tool.available_to_model())
            .cloned()
            .or_else(|| {
                self.tools
                    .iter()
                    .find(|(name, tool)| {
                        name.eq_ignore_ascii_case(&call.name) && tool.available_to_model()
                    })
                    .map(|(_, tool)| tool.clone())
            });
        let Some(tool) = tool else {
            return Precheck::Reject(crate::tool_args::unknown_tool_message(
                &call.name,
                &self.model_tool_names(),
            ));
        };
        let schema = tool.schema_json();
        if !call.arguments.is_object() {
            let raw = match &call.arguments {
                serde_json::Value::String(raw) => raw.clone(),
                other => other.to_string(),
            };
            return Precheck::Reject(crate::tool_args::malformed_json_message(
                &call.name,
                &raw,
                schema.as_ref(),
            ));
        }
        let mut arguments = call.arguments.clone();
        if let Some(schema) = schema.as_ref() {
            arguments = crate::tool_args::normalize_arguments(schema, arguments);
            let checked = if tool.is_unfoldable() {
                crate::tool_args::unfolded_arguments(schema, &arguments)
            } else {
                vec![arguments.clone()]
            };
            for variant in &checked {
                if let Err(message) =
                    crate::tool_args::validate_arguments(&call.name, schema, variant)
                {
                    return Precheck::Reject(message);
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
    /// (plan A.6). `None` when the reply must go through the ordered path.
    pub(crate) fn prepare_batch(
        &self,
        calls: &[ToolCall],
    ) -> Result<Option<PreparedBatch>, String> {
        use crate::schedule::CallClass;
        if calls.len() < 2 || read_only_batching_disabled(&self.config) {
            return Ok(None);
        }
        let mut prepared = Vec::with_capacity(calls.len());
        let mut classes = Vec::with_capacity(calls.len());
        for call in calls {
            match self.precheck_call(call) {
                Precheck::Defer => return Ok(None),
                Precheck::Reject(message) => {
                    classes.push(CallClass::Free);
                    prepared.push(PreparedCall::Reject {
                        call: call.clone(),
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
                        || tool.requires_approval()?
                        || tool.return_direct()
                    {
                        return Ok(None);
                    }
                    let serialized = serde_json::to_string(&arguments).unwrap_or_default();
                    // Handle and secret resolution must remain in the existing
                    // ordered path, where the full data-plane policy applies.
                    if serialized.contains('$') || serialized.contains("[SECRET:") {
                        return Ok(None);
                    }
                    self.config.guardrails.check("tool_input", &serialized)?;
                    let path = arguments
                        .get("path")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string);
                    classes.push(match (tool.parallel_safe(), path) {
                        (true, Some(path)) => CallClass::Path {
                            path,
                            mutates: tool.mutates(),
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
        Ok(Some(PreparedBatch {
            calls: prepared,
            classes,
        }))
    }
}

pub(crate) struct ReadOnlyBatchContext<'a, 'b> {
    pub history: &'a mut Vec<ChatMessage>,
    pub source_data: &'a mut HashMap<String, String>,
    pub total_tool_calls: &'a mut usize,
    pub warnings: &'a mut Vec<crate::types::Warning>,
    pub on_event: &'a mut Option<&'b mut (dyn FnMut(crate::types::StreamEvent) + Send)>,
    pub cancellation: Option<&'a CancellationToken>,
    pub stuck: Option<&'a mut crate::stuck::StuckGuard>,
}

/// Split a tool result into its text and its prepared images. An image that
/// cannot be decoded is a tool error (the text says so); a good one is stored
/// as the bytes that will be sent.
pub(crate) fn split_tool_parts(
    parts: Vec<MessagePart>,
    policy: &ish_models::images::ImagePolicy,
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
    (text, images)
}

/// The `tool_end` event data: the result the model sees, and for a tool that kept the full output
/// in a file, that file and its contents (the uncapped result).
pub(crate) fn tool_end_data(
    name: &str,
    result: &str,
    id: &str,
    output: &RawOutput,
) -> serde_json::Value {
    let mut data = serde_json::json!({"name": name, "result": result, "id": id});
    if let Some(path) = &output.path {
        data["raw_output_path"] = serde_json::json!(path.to_string_lossy());
        if let Ok(full) = std::fs::read_to_string(path) {
            data["full_result"] = serde_json::json!(full);
        }
    }
    data
}

/// What a tool left on disk next to its result text (from `ToolOutput`).
#[derive(Default)]
pub(crate) struct RawOutput {
    pub(crate) path: Option<std::path::PathBuf>,
}

enum Executed {
    Called(Result<ish_data_plane::tool_backend::ToolOutput, ToolCallError>),
    Rejected,
}

impl CoreRunner {
    pub(crate) async fn execute_read_only_batch(
        &self,
        batch: PreparedBatch,
        trace_id: &str,
        mut ctx: ReadOnlyBatchContext<'_, '_>,
    ) -> Result<(), String> {
        let PreparedBatch { calls, classes } = batch;
        let image_policy =
            ish_models::images::ImagePolicy::new(true, self.model.resolved_limits().image_limits);
        for item in &calls {
            if let PreparedCall::Run {
                call, arguments, ..
            } = item
            {
                if let Some(callback) = ctx.on_event.as_deref_mut() {
                    callback(crate::types::StreamEvent {
                        event_type: "tool_start".to_string(),
                        data: serde_json::json!({
                            "name": call.name,
                            "arguments": arguments,
                            "id": call.id,
                            "history": ctx.history,
                        }),
                        ..Default::default()
                    });
                }
            }
        }

        let cleanup_tools = calls
            .iter()
            .filter_map(|item| match item {
                PreparedCall::Run { tool, .. } => Some(tool.clone()),
                PreparedCall::Reject { .. } => None,
            })
            .collect::<Vec<_>>();
        let scopes: Vec<Option<crate::subagents::CallScope>> = calls
            .iter()
            .map(|item| match item {
                PreparedCall::Run { call, .. } => {
                    Some(crate::subagents::CallScope::new(call.id.clone()))
                }
                PreparedCall::Reject { .. } => None,
            })
            .collect();
        let scheduled = crate::schedule::run_scheduled(
            &classes,
            |_| {},
            |_, _| {},
            |index| {
                let call = &calls[index];
                let work = match call {
                    PreparedCall::Run {
                        tool, arguments, ..
                    } => Some((tool.clone(), arguments.clone())),
                    PreparedCall::Reject { .. } => None,
                };
                let scope = scopes[index].clone();
                async move {
                    match (work, scope) {
                        (Some((tool, arguments)), Some(scope)) => Executed::Called(
                            crate::subagents::CURRENT_CALL
                                .scope(scope, async move {
                                    tool.call_parts(
                                        arguments,
                                        ToolCallContext {
                                            source_data: None,
                                            cancellation: None,
                                            trace_id: None,
                                            parent_span_id: None,
                                        },
                                    )
                                    .await
                                })
                                .await,
                        ),
                        _ => Executed::Rejected,
                    }
                }
            },
        );
        let results = if let Some(cancellation) = ctx.cancellation {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    for tool in &cleanup_tools {
                        let _ = tool.finish_tool_output(false).await;
                    }
                    return Err("StreamCancelled: execution cancelled".to_string());
                }
                results = scheduled => results,
            }
        } else {
            scheduled.await
        };

        // Commit in the model's call order.
        let mut cleaned = 0usize;
        for (position, (item, result)) in calls.into_iter().zip(results).enumerate() {
            *ctx.total_tool_calls += 1;
            let (call, canonical_name, tool, arguments) = match item {
                PreparedCall::Reject { call, message } => {
                    ctx.history
                        .push(ChatMessage::tool(message, call.id, Some(call.name)));
                    continue;
                }
                PreparedCall::Run {
                    call,
                    canonical_name,
                    tool,
                    arguments,
                } => (call, canonical_name, tool, arguments),
            };
            cleaned += 1;
            let Executed::Called(result) = result else {
                continue;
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
                    let (text, images) = split_tool_parts(output.parts, &image_policy);
                    image_parts = images;
                    text
                }
                Err(ToolCallError::Fatal(error)) => {
                    for tool in cleanup_tools.iter().skip(cleaned - 1) {
                        let _ = tool.finish_tool_output(false).await;
                    }
                    return Err(error);
                }
                Err(ToolCallError::Recoverable(error)) => {
                    self.log_tool_failure(trace_id, &call.name).await;
                    format!("Error executing tool '{}': {error}", call.name)
                }
                Err(ToolCallError::RecoverableObservation(observation)) => {
                    self.log_tool_failure(trace_id, &call.name).await;
                    observation
                }
            };

            let masked_observation = if let Some(masker) = self.config.secret_masker.as_ref() {
                masker.mask_with_provenance(&raw_observation, &canonical_name)
            } else {
                raw_observation
            };
            if let Err(error) = self
                .config
                .guardrails
                .check("tool_output", &masked_observation)
            {
                for tool in cleanup_tools.iter().skip(cleaned - 1) {
                    let _ = tool.finish_tool_output(false).await;
                }
                return Err(error);
            }
            if let Err(error) = tool.finish_tool_output(true).await {
                for tool in cleanup_tools.iter().skip(cleaned) {
                    let _ = tool.finish_tool_output(false).await;
                }
                return Err(error);
            }
            ctx.source_data
                .insert(call.name.clone(), masked_observation.clone());

            let mut final_observation = masked_observation;
            if let Some(guard) = ctx.stuck.as_deref_mut() {
                if let Some(nudge) = guard.record(crate::stuck::Fingerprint::new(
                    &canonical_name,
                    &arguments,
                    &final_observation,
                )) {
                    final_observation.push_str("\n\n");
                    final_observation.push_str(nudge);
                }
            }

            if let (Some(callback), Some(scope)) =
                (ctx.on_event.as_deref_mut(), scopes[position].as_ref())
            {
                for event in scope.subagent_events() {
                    callback(event);
                }
            }
            if let Some(callback) = ctx.on_event.as_deref_mut() {
                callback(crate::types::StreamEvent {
                    event_type: "tool_end".to_string(),
                    data: tool_end_data(&canonical_name, &final_observation, &call.id, &raw_output),
                    ..Default::default()
                });
            }
            if image_parts.is_empty() {
                ctx.history.push(ChatMessage::tool(
                    final_observation,
                    call.id,
                    Some(call.name),
                ));
            } else {
                let mut parts = vec![MessagePart::text(final_observation)];
                parts.extend(image_parts);
                ctx.history
                    .push(ChatMessage::tool_parts(parts, call.id, Some(call.name)));
            }
        }

        Ok(())
    }

    async fn log_tool_failure(&self, trace_id: &str, name: &str) {
        if let Some(wal) = self.config.wal_logger.as_ref() {
            let wal = wal.clone();
            let trace_id = trace_id.to_string();
            let name = name.to_string();
            let _ = run_sqlite_blocking("log tool failure", move || {
                wal.log_span(&trace_id, "tool", &name, "error", None, 0.0)
                    .map_err(|error| error.to_string())
            })
            .await;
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

    #[test]
    fn async_policy_disables_read_only_batch_fast_path() {
        let mut config = RunnerConfig::default();
        assert!(!read_only_batching_disabled(&config));
        config.async_data_plane_access_control = Some(Arc::new(AsyncPolicy));
        assert!(read_only_batching_disabled(&config));
    }
}
