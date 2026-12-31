//! The OpenAI Chat Completions model: a [`ProviderModel`] for the `openai_chat` provider.

use crate::call::{ModelCallOptions, ModelEvent, ModelReply, ResolvedLimits};
use crate::types::{ChatMessage, ModelResponse};
use crate::wire::WireMessage;
use crate::{ModelBackend, ModelError, ProviderModel};
use async_trait::async_trait;
use serde_json::Value;

/// A Chat Completions model. Every call streams; no temperature is sent unless one is set.
pub struct OpenAIModel(ProviderModel);

impl OpenAIModel {
    /// `temperature` is optional: pass `None` to send none, or a number to send it as set.
    pub fn new(
        model: String,
        base_url: String,
        api_key: String,
        temperature: impl Into<Option<f64>>,
    ) -> Self {
        Self(ProviderModel::new(
            "openai_chat".to_string(),
            model,
            base_url,
            api_key,
            temperature,
        ))
    }

    pub fn with_reasoning_effort(self, reasoning_effort: Option<String>) -> Self {
        Self(self.0.with_reasoning_effort(reasoning_effort))
    }

    /// The underlying provider model, for the builder options of [`ProviderModel`].
    pub fn into_provider_model(self) -> ProviderModel {
        self.0
    }
}

#[async_trait]
impl ModelBackend for OpenAIModel {
    fn cost_rate_requirements(&self) -> Vec<crate::CostRateRequirement> {
        self.0.cost_rate_requirements()
    }

    fn resolved_limits(&self) -> ResolvedLimits {
        self.0.resolved_limits()
    }

    fn settings(&self) -> Vec<crate::settings::ModelSettings> {
        self.0.settings()
    }

    async fn generate(&self, history: &[ChatMessage]) -> Result<ModelResponse, String> {
        self.0.generate(history).await
    }

    async fn generate_with_tools_and_schema_model_error(
        &self,
        history: &[ChatMessage],
        tools: &[Value],
        schema: Option<&Value>,
    ) -> Result<ModelResponse, ModelError> {
        self.0
            .generate_with_tools_and_schema_model_error(history, tools, schema)
            .await
    }

    async fn generate_stream_with_tools_and_schema_model_error(
        &self,
        history: &[ChatMessage],
        tools: &[Value],
        schema: Option<&Value>,
        on_chunk: &mut (dyn FnMut(String) + Send),
    ) -> Result<ModelResponse, ModelError> {
        self.0
            .generate_stream_with_tools_and_schema_model_error(history, tools, schema, on_chunk)
            .await
    }

    async fn call(
        &self,
        history: &[ChatMessage],
        tools: &[Value],
        schema: Option<&Value>,
        options: &ModelCallOptions,
        on_event: &mut (dyn FnMut(ModelEvent) + Send),
    ) -> Result<ModelReply, ModelError> {
        self.0.call(history, tools, schema, options, on_event).await
    }

    async fn call_messages(
        &self,
        messages: &[WireMessage],
        tools: &[Value],
        schema: Option<&Value>,
        options: &ModelCallOptions,
        on_event: &mut (dyn FnMut(ModelEvent) + Send),
    ) -> Result<ModelReply, ModelError> {
        self.0
            .call_messages(messages, tools, schema, options, on_event)
            .await
    }
}
