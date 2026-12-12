use super::*;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub(crate) struct PreparedReadOnlyToolCall {
    pub(crate) call: ToolCall,
    pub(crate) canonical_name: String,
    pub(crate) tool: Arc<dyn ToolBackend>,
    pub(crate) arguments: serde_json::Value,
}

pub(crate) enum ToolCallCompletion {
    Completed(Result<String, ToolCallError>),
    Cancelled,
}

fn read_only_batching_disabled(config: &RunnerConfig) -> bool {
    config.enable_circuit_breaker
        || config.secret_masker.is_some()
        || config.data_plane_policy.is_some()
        || config.data_plane_access_control.is_some()
        || config.async_data_plane_access_control.is_some()
        || config.lifecycle_observer.is_some()
}

pub(crate) async fn call_tool_with_cancellation(
    tool: Arc<dyn ToolBackend>,
    arguments: serde_json::Value,
    source_data: Option<&HashMap<String, String>>,
    cancellation: Option<&CancellationToken>,
    trace_id: Option<&str>,
    parent_span_id: Option<&str>,
) -> ToolCallCompletion {
    if cancellation.is_some_and(CancellationToken::is_cancelled) {
        return ToolCallCompletion::Cancelled;
    }
    if tool.uses_staged_invocation() {
        let invocation = match tool.prepare_invocation(arguments).await {
            Ok(invocation) => invocation,
            Err(error) => return ToolCallCompletion::Completed(Err(error)),
        };
        if cancellation.is_some_and(CancellationToken::is_cancelled) {
            tool.discard_invocation(&invocation).await;
            return ToolCallCompletion::Cancelled;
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
                        ToolCallCompletion::Cancelled
                    }
                    result = call => ToolCallCompletion::Completed(result),
                };
            }
        }
        let result = call.await;
        if cancellation.is_some_and(CancellationToken::is_cancelled) {
            tool.discard_invocation(&invocation).await;
            ToolCallCompletion::Cancelled
        } else {
            ToolCallCompletion::Completed(result)
        }
    } else {
        let call = async {
            tool.call_with_runtime_context(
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
                    _ = cancellation.cancelled() => ToolCallCompletion::Cancelled,
                    result = call => ToolCallCompletion::Completed(result),
                }
            } else {
                ToolCallCompletion::Completed(call.await)
            }
        } else {
            let result = call.await;
            if cancellation.is_some_and(CancellationToken::is_cancelled) {
                ToolCallCompletion::Cancelled
            } else {
                ToolCallCompletion::Completed(result)
            }
        }
    }
}

impl CoreRunner {
    pub(crate) fn prepare_read_only_batch(
        &self,
        calls: &[ToolCall],
    ) -> Result<Option<Vec<PreparedReadOnlyToolCall>>, String> {
        if calls.len() < 2 || read_only_batching_disabled(&self.config) {
            return Ok(None);
        }

        let mut prepared = Vec::with_capacity(calls.len());
        let mut seen_tool_names = std::collections::HashSet::with_capacity(calls.len());
        for call in calls {
            let tool = self.tools.get(&call.name).cloned().or_else(|| {
                self.tools
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(&call.name))
                    .map(|(_, tool)| tool.clone())
            });
            let Some(tool) = tool else {
                return Ok(None);
            };
            let canonical_name = tool.name().to_string();
            if !seen_tool_names.insert(canonical_name.to_ascii_lowercase()) {
                // Results are committed to source_data under the tool name.
                // Keep repeated calls ordered so later calls observe earlier
                // results and deterministic same-key updates.
                return Ok(None);
            }
            if !tool.read_only()
                || !tool.parallel_safe()
                || tool.raw_handles()
                || tool.is_unfoldable()
            {
                return Ok(None);
            }
            if tool.requires_approval()? {
                return Ok(None);
            }
            if !call.arguments.is_object() {
                // Route invalid calls through the serial dispatcher, which
                // captures the typed error for the native API.
                return Ok(None);
            }
            let serialized = serde_json::to_string(&call.arguments).unwrap_or_default();
            // Handle and secret resolution must remain in the existing ordered
            // path, where the full data-plane policy is applied per call.
            if serialized.contains('$') || serialized.contains("[SECRET:") {
                return Ok(None);
            }
            self.config.guardrails.check("tool_input", &serialized)?;
            prepared.push(PreparedReadOnlyToolCall {
                call: call.clone(),
                canonical_name,
                tool,
                arguments: call.arguments.clone(),
            });
        }
        Ok(Some(prepared))
    }
}

pub(crate) struct ReadOnlyBatchContext<'a, 'b> {
    pub history: &'a mut Vec<ChatMessage>,
    pub source_data: &'a mut HashMap<String, String>,
    pub total_tool_calls: &'a mut usize,
    pub on_event: &'a mut Option<&'b mut (dyn FnMut(crate::types::StreamEvent) + Send)>,
    pub cancellation: Option<&'a CancellationToken>,
}

impl CoreRunner {
    pub(crate) async fn execute_read_only_batch(
        &self,
        prepared: Vec<PreparedReadOnlyToolCall>,
        trace_id: &str,
        ctx: ReadOnlyBatchContext<'_, '_>,
    ) -> Result<(), String> {
        for item in &prepared {
            if let Some(callback) = ctx.on_event.as_deref_mut() {
                callback(crate::types::StreamEvent {
                    event_type: "tool_start".to_string(),
                    data: serde_json::json!({
                        "name": item.call.name,
                        "arguments": item.call.arguments,
                        "id": item.call.id,
                        "history": ctx.history,
                    }),
                    ..Default::default()
                });
            }
        }

        let cleanup_tools = prepared
            .iter()
            .map(|item| item.tool.clone())
            .collect::<Vec<_>>();
        let calls = futures::future::join_all(
            prepared
                .iter()
                .map(|item| item.tool.call_classified(item.arguments.clone())),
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
                results = calls => results,
            }
        } else {
            calls.await
        };

        for (item_index, (item, result)) in prepared.into_iter().zip(results).enumerate() {
            *ctx.total_tool_calls += 1;
            let raw_observation = match result.map_err(ToolCallError::strip_recoverable) {
                Ok(observation) => observation,
                Err(ToolCallError::Fatal(error)) => {
                    for tool in cleanup_tools.iter().skip(item_index) {
                        let _ = tool.finish_tool_output(false).await;
                    }
                    return Err(error);
                }
                Err(ToolCallError::Recoverable(error)) => {
                    if let Some(wal) = self.config.wal_logger.as_ref() {
                        let wal = wal.clone();
                        let trace_id = trace_id.to_string();
                        let name = item.call.name.clone();
                        let _ = run_sqlite_blocking("log tool failure", move || {
                            wal.log_span(&trace_id, "tool", &name, "error", None, 0.0)
                                .map_err(|error| error.to_string())
                        })
                        .await;
                    }
                    format!("Error executing tool '{}': {error}", item.call.name)
                }
                Err(ToolCallError::RecoverableObservation(observation)) => {
                    if let Some(wal) = self.config.wal_logger.as_ref() {
                        let wal = wal.clone();
                        let trace_id = trace_id.to_string();
                        let name = item.call.name.clone();
                        let _ = run_sqlite_blocking("log tool failure", move || {
                            wal.log_span(&trace_id, "tool", &name, "error", None, 0.0)
                                .map_err(|error| error.to_string())
                        })
                        .await;
                    }
                    observation
                }
            };

            let masked_observation = if let Some(masker) = self.config.secret_masker.as_ref() {
                masker.mask_with_provenance(&raw_observation, &item.canonical_name)
            } else {
                raw_observation
            };
            if let Err(error) = self
                .config
                .guardrails
                .check("tool_output", &masked_observation)
            {
                for tool in cleanup_tools.iter().skip(item_index) {
                    let _ = tool.finish_tool_output(false).await;
                }
                return Err(error);
            }
            if let Err(error) = item.tool.finish_tool_output(true).await {
                for tool in cleanup_tools.iter().skip(item_index + 1) {
                    let _ = tool.finish_tool_output(false).await;
                }
                return Err(error);
            }
            ctx.source_data
                .insert(item.call.name.clone(), masked_observation.clone());

            let offloaded_observation = self
                .config
                .context_offload
                .as_ref()
                .and_then(|policy| {
                    ish_data_plane::protocols::offload_large_output(
                        &masked_observation,
                        policy.max_bytes,
                        &policy.offload_dir,
                        &item.canonical_name,
                        &item.call.id,
                        policy.preview_chars,
                    )
                })
                .unwrap_or(masked_observation);
            let final_observation = if self.config.auto_virtualize {
                match virtualize_tool_output(
                    &offloaded_observation,
                    true,
                    self.config.virtualize_threshold,
                    self.config.blob_table.as_ref(),
                ) {
                    Ok(value) => value,
                    Err(error) => format!("Virtualization Error: {error}"),
                }
            } else {
                offloaded_observation
            };

            if let Some(callback) = ctx.on_event.as_deref_mut() {
                callback(crate::types::StreamEvent {
                    event_type: "tool_end".to_string(),
                    data: serde_json::json!({
                        "name": item.canonical_name,
                        "result": final_observation,
                        "id": item.call.id,
                    }),
                    ..Default::default()
                });
            }
            ctx.history.push(ChatMessage::tool(
                final_observation,
                item.call.id,
                Some(item.call.name),
            ));
        }

        Ok(())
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
