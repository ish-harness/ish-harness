use super::{CostRateRequirement, ModelBackend, ModelError};
use crate::call::{ModelCallOptions, ModelEvent, ModelReply, ResolvedLimits};
use crate::types::{ChatMessage, ModelResponse};
use crate::wire::WireMessage;
use async_trait::async_trait;

/// Ordered provider fallback. Each provider retains its own transport settings and retries.
pub struct ModelCascade {
    pub providers: Vec<std::sync::Arc<dyn ModelBackend>>,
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
                Err(error) => {
                    return Err(ModelError::Other(format!(
                        "Model cascade stopped at provider {}: {error}",
                        index + 1
                    )))
                }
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
                Err(error) => {
                    return Err(ModelError::Other(format!(
                        "Model cascade stopped at provider {}: {error}",
                        index + 1
                    )))
                }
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
                Err(error) => {
                    return Err(ModelError::Other(format!(
                        "Model cascade stopped at provider {}: {error}",
                        index + 1
                    )))
                }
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
                Err(error) => {
                    return Err(ModelError::Other(format!(
                        "Model cascade stopped at provider {}: {error}",
                        index + 1
                    )))
                }
            }
        }
        Err(ModelError::Other(format!(
            "All model cascade providers failed: {}",
            failures.join("; ")
        )))
    }
}
