use super::{CostRateRequirement, ModelBackend, ModelError};
use crate::call::{ModelCallOptions, ModelEvent, ModelReply, ResolvedLimits};
use crate::types::{ChatMessage, ModelResponse};
use crate::wire::WireMessage;
use async_trait::async_trait;

/// Ordered provider fallback. Each provider retains its own transport settings and retries.
pub struct ModelCascade {
    pub providers: Vec<std::sync::Arc<dyn ModelBackend>>,
}

/// The error of a cascade that stops at member `index`: the window and length errors the loop
/// acts on pass through as they are, any other terminal error is named with its provider.
fn stopped_at(index: usize, error: ModelError) -> ModelError {
    match error {
        ModelError::ContextOverflow(_)
        | ModelError::LengthError(_)
        | ModelError::RoomTooSmall { .. } => error,
        error => ModelError::Other(format!(
            "Model cascade stopped at provider {}: {error}",
            index + 1
        )),
    }
}

impl ModelCascade {
    /// The largest reply limit any member configures: the limit the loop plans with, which no
    /// member's own limit may be exceeded by.
    fn largest_reply_limit(&self) -> Option<u32> {
        self.providers
            .iter()
            .filter_map(|provider| provider.resolved_limits().reply_limit)
            .max()
    }

    /// The options one member is called with. A reply limit the loop left at the cascade's
    /// largest is replaced by the member's own configured limit; a narrower one (the loop's
    /// room in the window) still caps the member.
    fn options_for(
        &self,
        provider: &std::sync::Arc<dyn ModelBackend>,
        options: &ModelCallOptions,
    ) -> ModelCallOptions {
        let mut member = options.clone();
        member.reply_limit = match (options.reply_limit, self.largest_reply_limit()) {
            (Some(limit), Some(largest)) if limit == largest => None,
            (Some(limit), _) => Some(
                provider
                    .resolved_limits()
                    .reply_limit
                    .map_or(limit, |own| own.min(limit)),
            ),
            (None, _) => None,
        };
        member
    }
}

#[async_trait]
impl ModelBackend for ModelCascade {
    fn cost_rate_requirements(&self) -> Vec<CostRateRequirement> {
        if self.providers.is_empty() {
            return vec![CostRateRequirement::AgentFallback];
        }
        self.providers
            .iter()
            .flat_map(|provider| provider.cost_rate_requirements())
            .collect()
    }

    fn resolved_limits(&self) -> ResolvedLimits {
        let mut limits = self
            .providers
            .first()
            .map(|provider| provider.resolved_limits())
            .unwrap_or_default();
        limits.reply_limit = self.largest_reply_limit();
        limits
    }

    async fn call(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
        schema: Option<&serde_json::Value>,
        options: &ModelCallOptions,
        on_event: &mut (dyn FnMut(ModelEvent) + Send),
    ) -> Result<ModelReply, ModelError> {
        if self.providers.is_empty() {
            return Err(ModelError::Configuration(
                "Model cascade requires at least one provider".into(),
            ));
        }
        let mut failures = Vec::new();
        for (index, provider) in self.providers.iter().enumerate() {
            match provider
                .call(
                    history,
                    tools,
                    schema,
                    &self.options_for(provider, options),
                    on_event,
                )
                .await
            {
                Ok(reply) => return Ok(reply),
                Err(error) if !error.is_terminal_for_cascade() => {
                    failures.push(format!("provider {}: {error}", index + 1))
                }
                Err(error) => return Err(stopped_at(index, error)),
            }
        }
        Err(ModelError::Other(format!(
            "All model cascade providers failed: {}",
            failures.join("; ")
        )))
    }

    async fn call_messages(
        &self,
        messages: &[WireMessage],
        tools: &[serde_json::Value],
        schema: Option<&serde_json::Value>,
        options: &ModelCallOptions,
        on_event: &mut (dyn FnMut(ModelEvent) + Send),
    ) -> Result<ModelReply, ModelError> {
        if self.providers.is_empty() {
            return Err(ModelError::Configuration(
                "Model cascade requires at least one provider".into(),
            ));
        }
        let mut failures = Vec::new();
        for (index, provider) in self.providers.iter().enumerate() {
            match provider
                .call_messages(
                    messages,
                    tools,
                    schema,
                    &self.options_for(provider, options),
                    on_event,
                )
                .await
            {
                Ok(reply) => return Ok(reply),
                Err(error) if !error.is_terminal_for_cascade() => {
                    failures.push(format!("provider {}: {error}", index + 1))
                }
                Err(error) => return Err(stopped_at(index, error)),
            }
        }
        Err(ModelError::Other(format!(
            "All model cascade providers failed: {}",
            failures.join("; ")
        )))
    }

    async fn generate(&self, history: &[ChatMessage]) -> Result<ModelResponse, String> {
        self.generate_with_tools(history, &[]).await
    }

    async fn generate_with_tools(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
    ) -> Result<ModelResponse, String> {
        self.generate_with_tools_and_schema(history, tools, None)
            .await
    }

    async fn generate_with_tools_and_schema(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
        schema: Option<&serde_json::Value>,
    ) -> Result<ModelResponse, String> {
        self.generate_with_tools_and_schema_model_error(history, tools, schema)
            .await
            .map_err(String::from)
    }

    async fn generate_with_tools_and_schema_model_error(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
        schema: Option<&serde_json::Value>,
    ) -> Result<ModelResponse, ModelError> {
        if self.providers.is_empty() {
            return Err(ModelError::Configuration(
                "Model cascade requires at least one provider".into(),
            ));
        }
        let mut failures = Vec::new();
        for (index, provider) in self.providers.iter().enumerate() {
            match provider
                .generate_with_tools_and_schema_model_error(history, tools, schema)
                .await
            {
                Ok(response) => return Ok(response),
                Err(error) if !error.is_terminal_for_cascade() => {
                    failures.push(format!("provider {}: {error}", index + 1))
                }
                Err(error) => return Err(stopped_at(index, error)),
            }
        }
        Err(ModelError::Other(format!(
            "All model cascade providers failed: {}",
            failures.join("; ")
        )))
    }

    async fn generate_stream_with_tools(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
        on_chunk: &mut (dyn FnMut(String) + Send),
    ) -> Result<ModelResponse, String> {
        self.generate_stream_with_tools_and_schema(history, tools, None, on_chunk)
            .await
    }

    async fn generate_stream_with_tools_and_schema(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
        schema: Option<&serde_json::Value>,
        on_chunk: &mut (dyn FnMut(String) + Send),
    ) -> Result<ModelResponse, String> {
        self.generate_stream_with_tools_and_schema_model_error(history, tools, schema, on_chunk)
            .await
            .map_err(String::from)
    }

    async fn generate_stream_with_tools_and_schema_model_error(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
        schema: Option<&serde_json::Value>,
        on_chunk: &mut (dyn FnMut(String) + Send),
    ) -> Result<ModelResponse, ModelError> {
        if self.providers.is_empty() {
            return Err(ModelError::Configuration(
                "Model cascade requires at least one provider".into(),
            ));
        }
        let mut failures = Vec::new();
        for (index, provider) in self.providers.iter().enumerate() {
            let mut buffered = Vec::new();
            let result = provider
                .generate_stream_with_tools_and_schema_model_error(
                    history,
                    tools,
                    schema,
                    &mut |chunk| buffered.push(chunk),
                )
                .await;
            match result {
                Ok(response) => {
                    for chunk in buffered {
                        on_chunk(chunk);
                    }
                    return Ok(response);
                }
                Err(error) if !error.is_terminal_for_cascade() => {
                    failures.push(format!("provider {}: {error}", index + 1))
                }
                Err(error) => return Err(stopped_at(index, error)),
            }
        }
        Err(ModelError::Other(format!(
            "All model cascade providers failed: {}",
            failures.join("; ")
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct StubBackend {
        reply_limit: Option<u32>,
        result: Mutex<Option<Result<ModelReply, ModelError>>>,
        seen_limits: Arc<Mutex<Vec<Option<u32>>>>,
    }

    impl StubBackend {
        fn new(
            reply_limit: Option<u32>,
            result: Result<ModelReply, ModelError>,
            seen_limits: Arc<Mutex<Vec<Option<u32>>>>,
        ) -> Self {
            Self {
                reply_limit,
                result: Mutex::new(Some(result)),
                seen_limits,
            }
        }
    }

    #[async_trait]
    impl ModelBackend for StubBackend {
        fn resolved_limits(&self) -> ResolvedLimits {
            ResolvedLimits {
                reply_limit: self.reply_limit,
                ..ResolvedLimits::default()
            }
        }

        async fn generate(&self, _history: &[ChatMessage]) -> Result<ModelResponse, String> {
            unreachable!()
        }

        async fn call(
            &self,
            _history: &[ChatMessage],
            _tools: &[serde_json::Value],
            _schema: Option<&serde_json::Value>,
            options: &ModelCallOptions,
            _on_event: &mut (dyn FnMut(ModelEvent) + Send),
        ) -> Result<ModelReply, ModelError> {
            self.seen_limits.lock().unwrap().push(options.reply_limit);
            self.result
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| Err(ModelError::Other("exhausted".into())))
        }

        async fn call_messages(
            &self,
            _messages: &[WireMessage],
            _tools: &[serde_json::Value],
            _schema: Option<&serde_json::Value>,
            options: &ModelCallOptions,
            _on_event: &mut (dyn FnMut(ModelEvent) + Send),
        ) -> Result<ModelReply, ModelError> {
            self.seen_limits.lock().unwrap().push(options.reply_limit);
            self.result
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| Err(ModelError::Other("exhausted".into())))
        }

        async fn generate_with_tools_and_schema_model_error(
            &self,
            _history: &[ChatMessage],
            _tools: &[serde_json::Value],
            _schema: Option<&serde_json::Value>,
        ) -> Result<ModelResponse, ModelError> {
            self.seen_limits.lock().unwrap().push(None);
            self.result
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| Err(ModelError::Other("exhausted".into())))
                .map(|reply| reply.response)
        }

        async fn generate_stream_with_tools_and_schema_model_error(
            &self,
            history: &[ChatMessage],
            tools: &[serde_json::Value],
            schema: Option<&serde_json::Value>,
            _on_chunk: &mut (dyn FnMut(String) + Send),
        ) -> Result<ModelResponse, ModelError> {
            self.generate_with_tools_and_schema_model_error(history, tools, schema)
                .await
        }
    }

    fn ok_reply() -> ModelReply {
        ModelReply::from_response(ModelResponse {
            content: Some("ok".into()),
            tool_calls: Vec::new(),
            prompt_tokens: 1,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: 1,
            reasoning_tokens: 0,
            total_tokens: 2,
            latency_ms: 1.0,
            provider: None,
            model: None,
            estimated_cost_usd: None,
            cost_rate_provenance: None,
        })
    }

    #[tokio::test]
    async fn cascade_preserves_loop_errors_on_call_and_call_messages() {
        for err in [
            ModelError::ContextOverflow("too long".into()),
            ModelError::LengthError("max tokens too large".into()),
            ModelError::RoomTooSmall {
                room: 100,
                needed: 1_024,
            },
        ] {
            let first_seen = Arc::new(Mutex::new(Vec::new()));
            let second_seen = Arc::new(Mutex::new(Vec::new()));
            let cascade = ModelCascade {
                providers: vec![
                    Arc::new(StubBackend::new(
                        Some(8_192),
                        Err(err.clone()),
                        first_seen.clone(),
                    )),
                    Arc::new(StubBackend::new(
                        Some(8_192),
                        Ok(ok_reply()),
                        second_seen.clone(),
                    )),
                ],
            };
            let got = cascade
                .call(&[], &[], None, &ModelCallOptions::default(), &mut |_| {})
                .await
                .unwrap_err();
            assert_eq!(got, err);
            assert_eq!(second_seen.lock().unwrap().len(), 0);

            let first_seen_msg = Arc::new(Mutex::new(Vec::new()));
            let second_seen_msg = Arc::new(Mutex::new(Vec::new()));
            let cascade_msg = ModelCascade {
                providers: vec![
                    Arc::new(StubBackend::new(
                        Some(8_192),
                        Err(err.clone()),
                        first_seen_msg.clone(),
                    )),
                    Arc::new(StubBackend::new(
                        Some(8_192),
                        Ok(ok_reply()),
                        second_seen_msg.clone(),
                    )),
                ],
            };
            let got_msg = cascade_msg
                .call_messages(&[], &[], None, &ModelCallOptions::default(), &mut |_| {})
                .await
                .unwrap_err();
            assert_eq!(got_msg, err);
            assert_eq!(second_seen_msg.lock().unwrap().len(), 0);
        }
    }

    #[tokio::test]
    async fn cascade_preserves_loop_errors_on_the_generate_methods() {
        for err in [
            ModelError::ContextOverflow("too long".into()),
            ModelError::LengthError("max tokens too large".into()),
            ModelError::RoomTooSmall {
                room: 100,
                needed: 1_024,
            },
        ] {
            for streaming in [false, true] {
                let second_seen = Arc::new(Mutex::new(Vec::new()));
                let cascade = ModelCascade {
                    providers: vec![
                        Arc::new(StubBackend::new(
                            Some(8_192),
                            Err(err.clone()),
                            Arc::new(Mutex::new(Vec::new())),
                        )),
                        Arc::new(StubBackend::new(
                            Some(8_192),
                            Ok(ok_reply()),
                            second_seen.clone(),
                        )),
                    ],
                };
                let got = if streaming {
                    cascade
                        .generate_stream_with_tools_and_schema_model_error(
                            &[],
                            &[],
                            None,
                            &mut |_| {},
                        )
                        .await
                } else {
                    cascade
                        .generate_with_tools_and_schema_model_error(&[], &[], None)
                        .await
                }
                .unwrap_err();
                assert_eq!(got, err, "streaming: {streaming}");
                assert_eq!(second_seen.lock().unwrap().len(), 0);
            }
        }
    }

    #[tokio::test]
    async fn cascade_uses_member_reply_limit_when_loop_passes_largest() {
        let first_seen = Arc::new(Mutex::new(Vec::new()));
        let second_seen = Arc::new(Mutex::new(Vec::new()));
        let cascade = ModelCascade {
            providers: vec![
                Arc::new(StubBackend::new(
                    Some(16_384),
                    Err(ModelError::RequestTransport("timeout".into())),
                    first_seen.clone(),
                )),
                Arc::new(StubBackend::new(
                    Some(8_192),
                    Ok(ok_reply()),
                    second_seen.clone(),
                )),
            ],
        };
        assert_eq!(cascade.resolved_limits().reply_limit, Some(16_384));
        let options = ModelCallOptions {
            reply_limit: Some(16_384),
            ..ModelCallOptions::default()
        };
        cascade
            .call(&[], &[], None, &options, &mut |_| {})
            .await
            .unwrap();
        assert_eq!(*first_seen.lock().unwrap(), vec![None]);
        assert_eq!(*second_seen.lock().unwrap(), vec![None]);
    }
}
