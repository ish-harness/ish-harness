use crate::{CostRateRequirement, ModelBackend, ModelError, ResolvedLimits};
use async_trait::async_trait;
use ish_data_plane::types::{ChatMessage, ModelResponse};
use serde_json::Value;
use std::sync::Arc;

/// Common request passed to a host-language model implementation.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct HostModelRequest {
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    #[serde(default)]
    pub options: Value,
}

/// A host-language model callback invoked by the Rust-owned agent loop.
///
/// The runner owns tool selection, retries, accounting, lifecycle, and turn
/// control. A host callback only supplies one model response for the request
/// Rust prepared, including the available tool schemas and optional output
/// schema.
#[async_trait]
pub trait HostModelCallback: Send + Sync {
    async fn generate(&self, request: HostModelRequest) -> Result<ModelResponse, String>;

    /// Streaming form: the host may deliver text chunks through `on_chunk` before the response.
    /// The default calls [`generate`](Self::generate) and emits the whole content as one chunk.
    async fn generate_stream(
        &self,
        request: HostModelRequest,
        on_chunk: &mut (dyn FnMut(String) + Send),
    ) -> Result<ModelResponse, String> {
        let response = self.generate(request).await?;
        if let Some(content) = response.content.as_ref().filter(|text| !text.is_empty()) {
            on_chunk(content.clone());
        }
        Ok(response)
    }
}

/// Adapter that lets each language SDK provide a custom model implementation
/// while keeping agent execution and all shared model-loop behavior in Rust.
pub struct HostModelBackend {
    callback: Arc<dyn HostModelCallback>,
    options: Value,
}

impl HostModelBackend {
    pub fn new(callback: Arc<dyn HostModelCallback>) -> Self {
        Self::with_options(callback, Value::Object(Default::default()))
    }

    pub fn with_options(callback: Arc<dyn HostModelCallback>, options: Value) -> Self {
        Self { callback, options }
    }

    fn request(
        &self,
        messages: &[ChatMessage],
        tools: &[Value],
        output_schema: Option<&Value>,
    ) -> HostModelRequest {
        HostModelRequest {
            messages: messages.to_vec(),
            // ISH-private schema markers (x-ish-unfoldable, ...) never reach a host provider.
            tools: crate::schema_annotations::strip_tool_annotations(tools),
            output_schema: output_schema.cloned(),
            options: self.options.clone(),
        }
    }
}

#[async_trait]
impl ModelBackend for HostModelBackend {
    /// What the model's configuration says of images: its `images` option, else the model
    /// table's answer for its `model`, else off.
    fn resolved_limits(&self) -> ResolvedLimits {
        let option = |name: &str| self.options.get(name);
        let listed = || {
            option("model")
                .and_then(Value::as_str)
                .and_then(crate::limits::lookup)
                .is_some_and(|entry| entry.vision)
        };
        ResolvedLimits {
            images: option("images")
                .and_then(Value::as_bool)
                .unwrap_or_else(listed),
            ..ResolvedLimits::default()
        }
    }

    async fn generate(&self, history: &[ChatMessage]) -> Result<ModelResponse, String> {
        self.callback
            .generate(self.request(history, &[], None))
            .await
    }

    fn cost_rate_requirements(&self) -> Vec<CostRateRequirement> {
        vec![CostRateRequirement::AgentFallback]
    }

    async fn generate_with_tools(
        &self,
        history: &[ChatMessage],
        tools: &[Value],
    ) -> Result<ModelResponse, String> {
        self.callback
            .generate(self.request(history, tools, None))
            .await
    }

    async fn generate_with_tools_and_schema(
        &self,
        history: &[ChatMessage],
        tools: &[Value],
        output_schema: Option<&Value>,
    ) -> Result<ModelResponse, String> {
        self.callback
            .generate(self.request(history, tools, output_schema))
            .await
    }

    async fn generate_with_tools_and_schema_model_error(
        &self,
        history: &[ChatMessage],
        tools: &[Value],
        output_schema: Option<&Value>,
    ) -> Result<ModelResponse, ModelError> {
        self.generate_with_tools_and_schema(history, tools, output_schema)
            .await
            .map_err(ModelError::from_legacy)
    }

    async fn generate_stream_with_tools_and_schema(
        &self,
        history: &[ChatMessage],
        tools: &[Value],
        output_schema: Option<&Value>,
        on_chunk: &mut (dyn FnMut(String) + Send),
    ) -> Result<ModelResponse, String> {
        self.callback
            .generate_stream(self.request(history, tools, output_schema), on_chunk)
            .await
    }

    async fn generate_stream_with_tools_and_schema_model_error(
        &self,
        history: &[ChatMessage],
        tools: &[Value],
        output_schema: Option<&Value>,
        on_chunk: &mut (dyn FnMut(String) + Send),
    ) -> Result<ModelResponse, ModelError> {
        self.generate_stream_with_tools_and_schema(history, tools, output_schema, on_chunk)
            .await
            .map_err(ModelError::from_legacy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ish_data_plane::types::ToolCall;
    use parking_lot::Mutex;

    struct CaptureCallback {
        seen: Arc<Mutex<Option<HostModelRequest>>>,
    }

    #[async_trait]
    impl HostModelCallback for CaptureCallback {
        async fn generate(&self, request: HostModelRequest) -> Result<ModelResponse, String> {
            *self.seen.lock() = Some(request);
            Ok(ModelResponse {
                content: Some("host response".into()),
                tool_calls: vec![ToolCall {
                    id: "call-1".into(),
                    name: "lookup".into(),
                    arguments: serde_json::json!({"key":"value"}),
                }],
                prompt_tokens: 2,
                cached_prompt_tokens: 0,
                cache_write_tokens: 0,
                completion_tokens: 3,
                reasoning_tokens: 0,
                total_tokens: 5,
                latency_ms: 1.0,
                provider: Some("host".into()),
                model: Some("fixture".into()),
                estimated_cost_usd: None,
                cost_rate_provenance: None,
            })
        }
    }

    #[test]
    fn a_host_model_takes_images_when_its_configuration_or_the_table_says_so() {
        let images = |options: Value| {
            let callback = Arc::new(Silent);
            HostModelBackend::with_options(callback, options)
                .resolved_limits()
                .images
        };
        assert!(!images(serde_json::json!({"model": "house-model"})));
        assert!(images(
            serde_json::json!({"model": "house-model", "images": true})
        ));
        assert!(images(serde_json::json!({"model": "gpt-4o"})));
        assert!(!images(
            serde_json::json!({"model": "gpt-4o", "images": false})
        ));
    }

    struct Silent;

    #[async_trait]
    impl HostModelCallback for Silent {
        async fn generate(&self, _request: HostModelRequest) -> Result<ModelResponse, String> {
            Err("not called".into())
        }
    }

    #[tokio::test]
    async fn callback_receives_shared_request_and_response_streams() {
        let seen = Arc::new(Mutex::new(None));
        let backend = HostModelBackend::with_options(
            Arc::new(CaptureCallback { seen: seen.clone() }),
            serde_json::json!({"temperature":0.2,"provider":"custom"}),
        );
        let messages = vec![ChatMessage::user("question")];
        let tools = vec![serde_json::json!({"name":"lookup"})];
        let schema = serde_json::json!({"type":"object"});
        let mut chunks = Vec::new();
        let response = backend
            .generate_stream_with_tools_and_schema(&messages, &tools, Some(&schema), &mut |chunk| {
                chunks.push(chunk)
            })
            .await
            .unwrap();

        let observed = seen.lock().clone().unwrap();
        assert_eq!(observed.messages, messages);
        assert_eq!(observed.tools, tools);
        assert_eq!(observed.output_schema, Some(schema));
        assert_eq!(
            observed.options,
            serde_json::json!({"temperature":0.2,"provider":"custom"})
        );
        assert_eq!(response.tool_calls[0].name, "lookup");
        assert_eq!(chunks, ["host response"]);
    }

    #[tokio::test]
    async fn host_provider_never_receives_ish_private_schema_markers() {
        let seen = Arc::new(Mutex::new(None));
        let backend = HostModelBackend::with_options(
            Arc::new(CaptureCallback { seen: seen.clone() }),
            serde_json::json!({}),
        );
        let tools = vec![
            serde_json::json!({"type": "function", "function": {"name": "lookup",
            "parameters": {"type": "object", "x-ish-unfoldable": true,
                "properties": {"q": {"type": "string", "x-ish-unfold-strategy": "zip"}}}}}),
        ];
        backend
            .generate_stream_with_tools_and_schema(
                &[ChatMessage::user("q")],
                &tools,
                None,
                &mut |_| {},
            )
            .await
            .unwrap();
        let observed = seen.lock().clone().unwrap();
        assert_eq!(
            observed.tools[0]["function"]["parameters"],
            serde_json::json!({"type": "object", "properties": {"q": {"type": "string"}}})
        );
    }
}
