use super::transport::retry_delay_seconds;
use super::usage::{
    anthropic_cache_tokens, anthropic_prompt_tokens, gemini_completion_tokens,
    openai_chat_cached_tokens, openai_responses_cached_tokens,
};
use super::*;

mod provider_request_tests {
    use super::{
        anthropic_cache_tokens, anthropic_prompt_tokens, gemini_completion_tokens,
        openai_chat_cached_tokens, openai_responses_cached_tokens, retry_delay_seconds,
        ProviderModel,
    };
    use crate::models::request_builders::{
        openai_chat_messages_json, openai_chat_request_body, openai_chat_stream_request_body,
        OpenAiChatStreamOptions,
    };
    use crate::types::{ChatMessage, ToolCall};
    use serde_json::Value;
    use std::time::Duration;

    struct LegacyBackend {
        failure: Option<String>,
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl super::ModelBackend for LegacyBackend {
        async fn generate(
            &self,
            _history: &[ChatMessage],
        ) -> Result<crate::types::ModelResponse, String> {
            use std::sync::atomic::Ordering;
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(error) = &self.failure {
                return Err(error.clone());
            }
            Ok(crate::types::ModelResponse {
                content: Some("ok".into()),
                tool_calls: vec![],
                prompt_tokens: 0,
                cached_prompt_tokens: 0,
                cache_write_tokens: 0,
                completion_tokens: 0,
                reasoning_tokens: 0,
                total_tokens: 0,
                latency_ms: 0.0,
                provider: None,
                model: None,
                estimated_cost_usd: None,
                cost_rate_provenance: None,
            })
        }
    }

    #[test]
    fn model_error_classification_is_typed_and_legacy_messages_convert_at_the_boundary() {
        use super::ModelError;
        assert!(ModelError::ProviderResponse {
            status: Some(401),
            message: "denied".into()
        }
        .is_terminal_for_cascade());
        assert!(!ModelError::ProviderResponse {
            status: Some(429),
            message: "retry".into()
        }
        .is_terminal_for_cascade());
        assert!(!ModelError::RequestTransport("offline".into()).is_terminal_for_cascade());
        assert!(!ModelError::Configuration("bad option".into()).is_terminal_for_cascade());
        assert!(ModelError::InvalidProviderAccounting("bad cost".into()).is_terminal_for_cascade());

        let legacy = ModelError::from_legacy("Model API error (401): invalid key".into());
        assert_eq!(
            legacy,
            ModelError::ProviderResponse {
                status: Some(401),
                message: "invalid key".into()
            }
        );
        assert_eq!(legacy.to_string(), "Model API error (401): invalid key");
    }

    #[tokio::test]
    async fn cascade_preserves_terminal_classification_for_legacy_custom_backend_strings() {
        use super::{ModelBackend, ModelCascade};
        use std::sync::atomic::AtomicUsize;
        let first_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let second_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let cascade = ModelCascade {
            providers: vec![
                std::sync::Arc::new(LegacyBackend {
                    failure: Some("Model API error (401): invalid key".into()),
                    calls: first_calls.clone(),
                }),
                std::sync::Arc::new(LegacyBackend {
                    failure: None,
                    calls: second_calls.clone(),
                }),
            ],
        };
        let error = cascade.generate(&[]).await.unwrap_err();
        assert!(error.contains("Model cascade stopped at provider 1"));
        assert!(error.contains("Model API error (401): invalid key"));
        assert_eq!(first_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(second_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn cascade_uses_next_provider_after_retryable_failure() {
        use super::{ModelBackend, ModelCascade};
        use std::sync::atomic::AtomicUsize;
        let first_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let second_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let cascade = ModelCascade {
            providers: vec![
                std::sync::Arc::new(LegacyBackend {
                    failure: Some("Model API error (429): rate limited".into()),
                    calls: first_calls.clone(),
                }),
                std::sync::Arc::new(LegacyBackend {
                    failure: None,
                    calls: second_calls.clone(),
                }),
            ],
        };

        let response = cascade.generate(&[]).await.expect("fallback succeeds");
        assert_eq!(response.content.as_deref(), Some("ok"));
        assert_eq!(first_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(second_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn model_backend_string_boundary_remains_compatible_for_configuration_errors() {
        use super::ModelBackend;
        let model = ProviderModel::new(
            "openai_chat".into(),
            "test-model".into(),
            "https://example.test/v1".into(),
            "key".into(),
            0.0,
        )
        .with_gateway_options(
            Some(&serde_json::json!(["not", "an", "object"])),
            None,
            None,
        );
        let error: String = model.generate(&[]).await.unwrap_err();
        assert_eq!(
            error,
            "ModelConfigurationError: extra_headers must be a JSON object of string values"
        );
    }

    fn request_body(provider: &str, max_output_tokens: Option<u32>) -> Value {
        let model = ProviderModel::new(
            provider.to_string(),
            "test-model".to_string(),
            "http://127.0.0.1".to_string(),
            "test-key".to_string(),
            0.0,
        )
        .with_max_output_tokens(max_output_tokens);
        let (_, request) = model
            .build_provider_request(&[], &[], false)
            .expect("provider request builds");
        let request = request.build().expect("request is valid");
        serde_json::from_slice(
            request
                .body()
                .and_then(reqwest::Body::as_bytes)
                .expect("provider request has JSON body"),
        )
        .expect("provider body is JSON")
    }

    fn custom_request_body(provider: &str, caching: bool) -> Value {
        let model = ProviderModel::new(
            provider.to_string(),
            "test-model".to_string(),
            "http://127.0.0.1/v1".to_string(),
            "test-key".to_string(),
            0.0,
        )
        .with_anthropic_prompt_caching(caching);
        let history = [
            ChatMessage::system("stable system instructions"),
            ChatMessage::user("request that changes each run"),
        ];
        let tools = [
            serde_json::json!({"type":"function", "function":{"name":"first", "description":"first tool", "parameters":{"type":"object","properties":{}}}}),
            serde_json::json!({"type":"function", "function":{"name":"last", "description":"last tool", "parameters":{"type":"object","properties":{}}}}),
        ];
        let (_, request) = model
            .build_provider_request(&history, &tools, false)
            .expect("provider request builds");
        let request = request.build().expect("request is valid");
        serde_json::from_slice(
            request
                .body()
                .and_then(reqwest::Body::as_bytes)
                .expect("provider request has JSON body"),
        )
        .expect("provider body is JSON")
    }

    async fn call_cost_fixture(
        body: &str,
        header_cost: Option<&str>,
    ) -> Result<crate::types::ModelResponse, String> {
        use crate::models::ModelBackend;
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let body = body.to_string();
        let header_cost = header_cost.map(str::to_owned);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            loop {
                let count = stream.read(&mut buffer).unwrap();
                request.extend_from_slice(&buffer[..count]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let cost_header = header_cost
                .map(|cost| format!("x-litellm-response-cost: {cost}\r\n"))
                .unwrap_or_default();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{cost_header}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(), body
            ).unwrap();
        });
        let model = ProviderModel::new(
            "openai_chat".into(),
            "fixture-model".into(),
            format!("http://{address}/v1"),
            "fixture-key".into(),
            0.0,
        )
        .with_cost_rates(Some(1000.0), Some(2000.0));
        let result = model.generate(&[ChatMessage::user("test")]).await;
        server.join().unwrap();
        result
    }

    #[test]
    fn provider_timeout_is_applied_per_request_without_rebuilding_client() {
        for provider in ["anthropic", "gemini", "openai_responses"] {
            let model = ProviderModel::new(
                provider.to_string(),
                "test-model".to_string(),
                "http://127.0.0.1".to_string(),
                "test-key".to_string(),
                0.0,
            )
            .with_timeout_seconds(3.5);
            let (_, request) = model
                .build_provider_request(&[], &[], false)
                .expect("provider request builds");
            let request = request.build().expect("request is valid");
            assert_eq!(request.timeout(), Some(&Duration::from_millis(3500)));
        }

        let model = ProviderModel::new(
            "openai_chat".to_string(),
            "test-model".to_string(),
            "http://127.0.0.1/v1".to_string(),
            "test-key".to_string(),
            0.0,
        )
        .with_timeout_seconds(3.5);
        assert_eq!(
            model
                .openai
                .as_ref()
                .expect("OpenAI adapter exists")
                .timeout,
            Duration::from_millis(3500)
        );

        let clamped = ProviderModel::new(
            "openai_chat".to_string(),
            "test-model".to_string(),
            "http://127.0.0.1/v1".to_string(),
            "test-key".to_string(),
            0.0,
        )
        .with_timeout_seconds(-1.0);
        assert_eq!(
            clamped
                .openai
                .as_ref()
                .expect("OpenAI adapter exists")
                .timeout,
            Duration::from_millis(100)
        );
    }

    #[test]
    fn cached_token_costs_require_separate_configured_rates() {
        let model = ProviderModel::new(
            "anthropic".to_string(),
            "test-model".to_string(),
            "http://127.0.0.1".to_string(),
            "test-key".to_string(),
            0.0,
        )
        .with_cost_rates(Some(2.0), Some(4.0));
        assert_eq!(model.estimated_cost(120, 30, 10, 20), None);

        let model = model.with_cache_cost_rates(Some(0.5), Some(3.0));
        let cost = model.estimated_cost(120, 30, 10, 20).unwrap();
        assert!((cost - 0.000285).abs() < 1e-12);
    }

    #[test]
    fn openai_usage_reports_cached_input_tokens_for_both_api_families() {
        assert_eq!(
            openai_chat_cached_tokens(&serde_json::json!({
                "prompt_tokens_details": {"cached_tokens": 17}
            })),
            17
        );
        assert_eq!(
            openai_responses_cached_tokens(&serde_json::json!({
                "input_tokens_details": {"cached_tokens": 23}
            })),
            23
        );
    }

    #[test]
    fn output_token_limit_maps_to_each_provider_request_field() {
        assert_eq!(request_body("anthropic", Some(321))["max_tokens"], 321);
        assert_eq!(
            request_body("gemini", Some(321))["generationConfig"]["maxOutputTokens"],
            321
        );
        assert_eq!(
            request_body("openai_responses", Some(321))["max_output_tokens"],
            321
        );
        assert_eq!(request_body("anthropic", None)["max_tokens"], 4096);
    }

    #[test]
    fn anthropic_prompt_caching_is_opt_in_and_marks_only_stable_prefixes() {
        let uncached = custom_request_body("anthropic", false);
        assert_eq!(uncached["system"], "stable system instructions");
        assert!(uncached["tools"][0].get("cache_control").is_none());
        assert!(uncached["tools"][1].get("cache_control").is_none());

        let cached = custom_request_body("anthropic", true);
        assert_eq!(cached["system"][0]["text"], "stable system instructions");
        assert_eq!(cached["system"][0]["cache_control"]["type"], "ephemeral");
        assert!(cached["tools"][0].get("cache_control").is_none());
        assert_eq!(cached["tools"][1]["cache_control"]["type"], "ephemeral");
        assert_eq!(
            cached["messages"][0]["content"][0]["text"],
            "request that changes each run"
        );
        assert!(cached["messages"][0].get("cache_control").is_none());
        let breakpoint_count = cached["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|tool| tool.get("cache_control").is_some())
            .count()
            + cached["system"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|block| block.get("cache_control").is_some())
                .count();
        assert_eq!(breakpoint_count, 2);
    }

    #[test]
    fn anthropic_cache_option_does_not_add_fields_to_other_providers() {
        let body = custom_request_body("openai_responses", true);
        assert!(body.get("cache_control").is_none());
        assert!(body.get("system").is_none());
        assert!(body["tools"][0].get("cache_control").is_none());

        let invalid = ProviderModel::new(
            "openai_chat".into(),
            "test-model".into(),
            "http://127.0.0.1/v1".into(),
            "test-key".into(),
            0.0,
        )
        .with_anthropic_prompt_caching(true);
        assert_eq!(
            invalid.gateway_config_error.as_deref(),
            Some("ModelConfigurationError: anthropic_prompt_caching is supported only by the Anthropic provider")
        );
        assert!(!invalid.anthropic_prompt_caching);
    }

    #[test]
    fn gemini_completion_usage_includes_billable_thought_tokens() {
        assert_eq!(
            gemini_completion_tokens(&serde_json::json!({
                "candidatesTokenCount": 7,
                "thoughtsTokenCount": 13
            })),
            Some(20)
        );
        assert_eq!(
            gemini_completion_tokens(&serde_json::json!({"candidatesTokenCount": 7})),
            Some(7)
        );
        assert_eq!(
            gemini_completion_tokens(&serde_json::json!({"thoughtsTokenCount": 13})),
            Some(13)
        );
        assert_eq!(
            gemini_completion_tokens(&serde_json::json!({"promptTokenCount": 5})),
            None
        );
        assert_eq!(
            gemini_completion_tokens(&serde_json::json!({
                "candidatesTokenCount": u64::MAX,
                "thoughtsTokenCount": 1
            })),
            Some(u64::MAX)
        );
    }

    #[test]
    fn anthropic_prompt_usage_includes_cache_tokens_and_saturates() {
        assert_eq!(
            anthropic_prompt_tokens(&serde_json::json!({
                "input_tokens": 10,
                "cache_read_input_tokens": 20,
                "cache_creation_input_tokens": 5
            })),
            Some(35)
        );
        assert_eq!(
            anthropic_prompt_tokens(&serde_json::json!({"input_tokens": 10})),
            Some(10)
        );
        assert_eq!(
            anthropic_prompt_tokens(&serde_json::json!({
                "input_tokens": u64::MAX,
                "cache_read_input_tokens": 1
            })),
            Some(u64::MAX)
        );
        assert_eq!(
            anthropic_cache_tokens(&serde_json::json!({
                "cache_read_input_tokens": 20,
                "cache_creation_input_tokens": 5
            })),
            (20, 5)
        );
        assert_eq!(
            anthropic_prompt_tokens(&serde_json::json!({"output_tokens": 3})),
            None
        );
    }

    #[test]
    fn retry_after_values_cannot_create_non_finite_sleep_durations() {
        let defaults = crate::transport::TransportOptions::default();
        assert_eq!(retry_delay_seconds(Some("NaN"), 2, &defaults), 2.0);
        assert_eq!(retry_delay_seconds(Some("inf"), 1, &defaults), 1.0);
        assert_eq!(retry_delay_seconds(Some("-inf"), 1, &defaults), 1.0);
        assert_eq!(retry_delay_seconds(Some("-4"), 1, &defaults), 1.0);
        assert_eq!(retry_delay_seconds(Some("0"), 1, &defaults), 1.0);
        assert_eq!(retry_delay_seconds(Some("120"), 1, &defaults), 60.0);
        assert_eq!(retry_delay_seconds(None, 3, &defaults), 4.0);
        assert_eq!(retry_delay_seconds(None, 9, &defaults), 60.0);
    }

    #[test]
    fn configured_retry_backoff_replaces_the_default_base_and_cap() {
        let options = crate::transport::TransportOptions::from_config(&serde_json::json!({
            "retry_backoff_base": 0.25,
            "retry_backoff_max": 1.5,
        }))
        .unwrap();
        assert_eq!(retry_delay_seconds(None, 0, &options), 0.25);
        assert_eq!(retry_delay_seconds(None, 2, &options), 1.0);
        assert_eq!(retry_delay_seconds(None, 5, &options), 1.5);
        assert_eq!(retry_delay_seconds(Some("120"), 1, &options), 1.5);
    }

    #[test]
    fn transport_options_are_validated() {
        use crate::transport::TransportOptions;
        let defaults = TransportOptions::from_config(&serde_json::json!({})).unwrap();
        assert_eq!(defaults, TransportOptions::default());
        assert_eq!(defaults.sse_max_line_bytes(), 16 * 1024 * 1024);
        let set = TransportOptions::from_config(&serde_json::json!({
            "connect_timeout": 2.5, "sse_max_line_bytes": 1024
        }))
        .unwrap();
        assert_eq!(set.connect_timeout, Some(2.5));
        assert_eq!(set.sse_max_line_bytes(), 1024);
        for (field, bad) in [
            ("connect_timeout", serde_json::json!(0)),
            ("retry_backoff_base", serde_json::json!(-1.0)),
            ("retry_backoff_max", serde_json::json!("1")),
            ("sse_max_line_bytes", serde_json::json!(0)),
            ("sse_max_line_bytes", serde_json::json!(1.5)),
        ] {
            let error =
                TransportOptions::from_config(&serde_json::json!({ field: bad })).unwrap_err();
            assert!(error.contains(field), "{error}");
        }
    }

    #[test]
    fn openai_chat_request_serializes_assistant_tool_calls_per_api_schema() {
        let assistant = ChatMessage {
            role: "assistant".into(),
            content: None,
            name: None,
            tool_calls: Some(vec![ToolCall {
                id: "call_123".into(),
                name: "lookup".into(),
                arguments: serde_json::json!({"query":"ish"}),
            }]),
            tool_call_id: None,
        };

        let body = openai_chat_request_body("test-model", &[assistant], &[], 0.0, Some(321), None);
        assert_eq!(body["max_completion_tokens"], 321);
        assert_eq!(
            body["messages"][0]["tool_calls"][0],
            serde_json::json!({
                "id": "call_123",
                "type": "function",
                "function": {
                    "name": "lookup",
                    "arguments": "{\"query\":\"ish\"}"
                }
            })
        );
        assert!(body["messages"][0]["tool_calls"][0].get("name").is_none());
        assert!(body["messages"][0]["tool_calls"][0]
            .get("arguments")
            .is_none());
    }

    #[test]
    fn gpt_5_tool_requests_omit_temperature_and_respect_reasoning_effort() {
        use super::model_supports_temperature;

        assert!(!model_supports_temperature("gpt-5"));
        assert!(model_supports_temperature("gpt-4.1"));

        let body_default = openai_chat_request_body(
            "gpt-5",
            &[ChatMessage::user("use the tool")],
            &[serde_json::json!({"type":"function","function":{"name":"lookup"}})],
            1.0,
            None,
            None,
        );
        assert!(body_default.get("temperature").is_none());
        assert!(body_default.get("reasoning_effort").is_none());

        let body_explicit = openai_chat_request_body(
            "gpt-5",
            &[ChatMessage::user("use the tool")],
            &[serde_json::json!({"type":"function","function":{"name":"lookup"}})],
            1.0,
            None,
            Some("high"),
        );
        assert_eq!(body_explicit["reasoning_effort"], "high");
    }

    #[test]
    fn openai_chat_streaming_and_non_streaming_use_the_same_message_schema() {
        let history = [
            ChatMessage::user("find it"),
            ChatMessage {
                role: "assistant".into(),
                content: None,
                name: None,
                tool_calls: Some(vec![ToolCall {
                    id: "call_stream".into(),
                    name: "lookup".into(),
                    arguments: serde_json::json!({"query":"ish"}),
                }]),
                tool_call_id: None,
            },
        ];

        let stream_messages = openai_chat_messages_json(&history);
        let non_stream_body =
            openai_chat_request_body("test-model", &history, &[], 0.0, None, None);
        assert_eq!(
            serde_json::Value::Array(stream_messages.clone()),
            non_stream_body["messages"]
        );
        assert_eq!(
            stream_messages[1]["tool_calls"][0]["function"]["arguments"],
            "{\"query\":\"ish\"}"
        );
    }

    #[test]
    fn gateway_options_merge_stream_options_and_override_only_include_usage() {
        let extra_body = serde_json::json!({"stream_options":{"vendor_flag":true,"include_usage":false},"service_tier":"priority"});
        let configured = openai_chat_stream_request_body(
            "test-model",
            &[ChatMessage::user("hello")],
            &[],
            0.0,
            OpenAiChatStreamOptions {
                max_output_tokens: None,
                base_url: "https://gateway.example/v1",
                extra_body: Some(&extra_body),
                include_usage: Some(true),
                reasoning_effort: None,
            },
        )
        .unwrap();
        assert_eq!(configured["stream_options"]["include_usage"], true);
        assert_eq!(configured["stream_options"]["vendor_flag"], true);
        assert_eq!(configured["service_tier"], "priority");

        let default = openai_chat_stream_request_body(
            "test-model",
            &[],
            &[],
            0.0,
            OpenAiChatStreamOptions {
                max_output_tokens: None,
                base_url: "https://api.openai.com/v1",
                extra_body: None,
                include_usage: None,
                reasoning_effort: None,
            },
        )
        .unwrap();
        assert_eq!(default["stream_options"]["include_usage"], true);
        let explicitly_disabled = openai_chat_stream_request_body(
            "test-model",
            &[],
            &[],
            0.0,
            OpenAiChatStreamOptions {
                max_output_tokens: None,
                base_url: "https://api.openai.com/v1",
                extra_body: None,
                include_usage: Some(false),
                reasoning_effort: None,
            },
        )
        .unwrap();
        assert_eq!(
            explicitly_disabled["stream_options"]["include_usage"],
            false
        );
    }

    #[test]
    fn gateway_options_validate_headers_and_extra_body_before_generation() {
        let valid = ProviderModel::new(
            "openai_chat".into(),
            "gpt-test".into(),
            "https://example.com/v1".into(),
            "secret".into(),
            0.0,
        )
        .with_gateway_options(
            Some(&serde_json::json!({"x-tenant":"blue"})),
            Some(&serde_json::json!({"service_tier":"priority"})),
            Some(true),
        );
        assert!(valid.gateway_config_error.is_none());
        assert_eq!(valid.extra_headers.get("x-tenant").unwrap(), "blue");
        let invalid_header = ProviderModel::new(
            "openai_chat".into(),
            "gpt-test".into(),
            "https://example.com/v1".into(),
            "secret".into(),
            0.0,
        )
        .with_gateway_options(Some(&serde_json::json!({"bad header":"value"})), None, None);
        assert!(invalid_header
            .gateway_config_error
            .as_deref()
            .unwrap()
            .contains("invalid extra header name"));
        let invalid_body = ProviderModel::new(
            "openai_chat".into(),
            "gpt-test".into(),
            "https://example.com/v1".into(),
            "secret".into(),
            0.0,
        )
        .with_gateway_options(None, Some(&serde_json::json!({"model":"wrong"})), None);
        assert!(invalid_body
            .gateway_config_error
            .as_deref()
            .unwrap()
            .contains("cannot override provider request field 'model'"));

        let null_options = ProviderModel::new(
            "openai_chat".into(),
            "gpt-test".into(),
            "https://example.com/v1".into(),
            "secret".into(),
            0.0,
        )
        .with_gateway_options(Some(&Value::Null), Some(&Value::Null), None);
        assert!(null_options.gateway_config_error.is_none());
        assert!(null_options.extra_headers.is_empty());
        assert!(null_options.extra_body.is_none());
    }

    #[tokio::test]
    async fn provider_reported_cost_overrides_estimates_and_invalid_costs_fail_closed() {
        let response = r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":2,"completion_tokens":3,"cost":0.0123}}"#;
        let json_cost = call_cost_fixture(response, None).await.unwrap();
        assert_eq!(json_cost.estimated_cost_usd, Some(0.0123));
        assert!(json_cost.cost_rate_provenance.is_none());

        let no_json_cost = r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":2,"completion_tokens":3}}"#;
        let header_cost = call_cost_fixture(no_json_cost, Some("0.0456"))
            .await
            .unwrap();
        assert_eq!(header_cost.estimated_cost_usd, Some(0.0456));
        assert!(header_cost.cost_rate_provenance.is_none());

        let fallback = call_cost_fixture(no_json_cost, None).await.unwrap();
        assert_eq!(fallback.estimated_cost_usd, Some(0.008));

        let invalid_json_cost = r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":2,"completion_tokens":3,"cost":-0.01}}"#;
        assert!(call_cost_fixture(invalid_json_cost, None)
            .await
            .unwrap_err()
            .starts_with("ProviderReportedCostError:"));
        assert!(call_cost_fixture(no_json_cost, Some("-0.01"))
            .await
            .unwrap_err()
            .starts_with("ProviderReportedCostError:"));
        assert!(call_cost_fixture(no_json_cost, Some("NaN"))
            .await
            .unwrap_err()
            .starts_with("ProviderReportedCostError:"));
        let non_finite_json_cost = r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":2,"completion_tokens":3,"cost":"Infinity"}}"#;
        assert!(call_cost_fixture(non_finite_json_cost, None)
            .await
            .unwrap_err()
            .starts_with("ProviderReportedCostError:"));
    }

    #[test]
    fn provider_request_bodies_apply_native_schemas_only_when_safely_mappable() {
        let schema = serde_json::json!({
            "type":"object",
            "properties":{"answer":{"type":"string"}},
            "required":["answer"],
            "additionalProperties":false
        });
        for (provider, path, expected, provider_schema) in [
            (
                "openai_responses",
                "/text/format/type",
                "json_schema",
                schema.clone(),
            ),
            (
                "gemini",
                "/generationConfig/responseMimeType",
                "application/json",
                serde_json::json!({
                    "type":"object",
                    "properties":{"answer":{"type":"string"}},
                    "required":["answer"]
                }),
            ),
        ] {
            let model = ProviderModel::new(
                provider.into(),
                "test-model".into(),
                "https://example.test/v1".into(),
                "key".into(),
                0.0,
            );
            let (_, request) = model
                .build_provider_request_with_schema(&[], &[], false, Some(&provider_schema))
                .unwrap();
            let request = request.build().unwrap();
            let body: Value =
                serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
            assert_eq!(
                body.pointer(path).and_then(Value::as_str),
                Some(expected),
                "{provider}"
            );
        }

        let unsupported_schema = serde_json::json!({"type":"object","properties":{"answer":{"type":"string","minLength":1}},"required":["answer"],"additionalProperties":false});
        let model = ProviderModel::new(
            "gemini".into(),
            "test-model".into(),
            "https://example.test/v1".into(),
            "key".into(),
            0.0,
        );
        let (_, request) = model
            .build_provider_request_with_schema(&[], &[], false, Some(&unsupported_schema))
            .unwrap();
        let request = request.build().unwrap();
        let body: Value =
            serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
        assert!(body.pointer("/generationConfig/responseSchema").is_none());

        let model = ProviderModel::new(
            "anthropic".into(),
            "test-model".into(),
            "https://example.test/v1".into(),
            "key".into(),
            0.0,
        );
        let (_, request) = model
            .build_provider_request_with_schema(&[], &[], false, Some(&schema))
            .unwrap();
        let request = request.build().unwrap();
        let body: Value =
            serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
        assert!(
            body.get("response_format").is_none(),
            "Anthropic remains on validated repair fallback"
        );
    }

    #[tokio::test]
    async fn openai_chat_request_includes_configured_output_token_limit() {
        use crate::models::ModelBackend;
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept provider request");
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            let body_start;
            let content_length;
            loop {
                let count = stream.read(&mut buffer).expect("read request");
                request.extend_from_slice(&buffer[..count]);
                if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                    body_start = index + 4;
                    let headers = String::from_utf8_lossy(&request[..index]);
                    content_length = headers
                        .lines()
                        .find_map(|line| {
                            let (key, value) = line.split_once(':')?;
                            key.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .expect("content length header");
                    while request.len() < body_start + content_length {
                        let count = stream.read(&mut buffer).expect("read request body");
                        request.extend_from_slice(&buffer[..count]);
                    }
                    break;
                }
            }
            let headers = String::from_utf8_lossy(&request[..body_start]).to_ascii_lowercase();
            let body: Value =
                serde_json::from_slice(&request[body_start..body_start + content_length])
                    .expect("valid provider request body");
            let response = r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response.len(),
                response
            )
            .expect("write fixture response");
            (headers, body)
        });

        let model = ProviderModel::new(
            "openai_chat".into(),
            "test-model".into(),
            format!("http://{address}/v1"),
            "test-key".into(),
            0.0,
        )
        .with_max_output_tokens(Some(321))
        .with_gateway_options(
            Some(&serde_json::json!({"x-tenant":"tenant-a"})),
            Some(&serde_json::json!({"service_tier":"priority"})),
            None,
        );
        let schema = serde_json::json!({
            "type":"object",
            "properties":{"answer":{"type":"string"}},
            "required":["answer"],
            "additionalProperties":false
        });
        model
            .generate_with_tools_and_schema(
                &[crate::types::ChatMessage::user("test")],
                &[],
                Some(&schema),
            )
            .await
            .expect("fixture response is valid");
        let (headers, body) = server.join().expect("fixture thread");
        assert_eq!(body["max_completion_tokens"], 321);
        assert_eq!(body["service_tier"], "priority");
        assert!(headers.contains("x-tenant: tenant-a"));
        assert_eq!(body["response_format"]["type"], "json_schema");
    }

    #[tokio::test]
    async fn zero_output_token_limit_fails_before_request() {
        use crate::models::ModelBackend;
        let model = ProviderModel::new(
            "anthropic".to_string(),
            "test-model".to_string(),
            "http://127.0.0.1".to_string(),
            "test-key".to_string(),
            0.0,
        )
        .with_max_output_tokens(Some(0));
        let error = model.generate(&[]).await.unwrap_err();
        assert!(error.contains("max_output_tokens"));
    }

    #[tokio::test]
    async fn non_finite_temperature_fails_before_request() {
        use crate::models::ModelBackend;
        let model = ProviderModel::new(
            "anthropic".to_string(),
            "test-model".to_string(),
            "http://127.0.0.1".to_string(),
            "test-key".to_string(),
            f64::NAN,
        );
        let error = model.generate(&[]).await.unwrap_err();
        assert!(error.contains("temperature must be finite"));
    }

    #[test]
    fn provider_requests_never_carry_private_schema_annotations() {
        let tools = vec![serde_json::json!({"type": "function", "function": {
            "name": "lookup",
            "description": "x-ish-unfoldable stays in prose",
            "parameters": {
                "type": "object",
                "x-ish-unfoldable": true,
                "properties": {"q": {"type": "string", "x-ish-unfold-strategy": "head"}}
            }
        }})];
        for provider in ["openai_responses", "anthropic", "gemini"] {
            for stream in [false, true] {
                let model = ProviderModel::new(
                    provider.to_string(),
                    "test-model".to_string(),
                    "http://127.0.0.1".to_string(),
                    "test-key".to_string(),
                    0.0,
                );
                let (_, request) = model
                    .build_provider_request(&[], &tools, stream)
                    .expect("provider request builds");
                let request = request.build().expect("request is valid");
                let body = String::from_utf8(
                    request
                        .body()
                        .and_then(reqwest::Body::as_bytes)
                        .expect("JSON body")
                        .to_vec(),
                )
                .expect("utf8 body");
                assert!(body.contains("lookup"), "{provider} must send the tool");
                assert!(
                    !body.contains("\"x-ish-unfoldable\""),
                    "{provider} leaked key"
                );
                assert!(
                    !body.contains("\"x-ish-unfold-strategy\""),
                    "{provider} leaked key"
                );
            }
        }
        let chat = openai_chat_request_body("test-model", &[], &tools, 0.0, None, None).to_string();
        assert!(chat.contains("lookup"));
        assert!(!chat.contains("\"x-ish-unfoldable\""));
        assert!(!chat.contains("\"x-ish-unfold-strategy\""));
    }
}
