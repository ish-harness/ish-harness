use super::*;

mod provider_request_tests {
    use super::ProviderModel;
    use crate::types::ChatMessage;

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
        for status in [400, 422] {
            assert!(ModelError::ProviderResponse {
                status: Some(status),
                message: "bad request".into(),
                retry_after_seconds: None,
            }
            .is_terminal_for_cascade());
        }
        // a member's own key, access or model name: the cascade falls over
        for status in [401, 403, 404] {
            assert!(!ModelError::ProviderResponse {
                status: Some(status),
                message: "denied".into(),
                retry_after_seconds: None,
            }
            .is_terminal_for_cascade());
        }
        assert!(!ModelError::ProviderResponse {
            status: Some(429),
            message: "retry".into(),
            retry_after_seconds: None,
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
                message: "invalid key".into(),
                retry_after_seconds: None,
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
                    failure: Some("Model API error (400): invalid request".into()),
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
        assert!(error.contains("Model API error (400): invalid request"));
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
    fn retry_after_values_cannot_create_non_finite_sleep_durations() {
        use crate::transport::{retry_delay_seconds, RetryDelay, TransportOptions};
        let defaults = TransportOptions::default();
        // an unusable Retry-After falls back to base * 2^attempt (1 s base) plus up to 25% jitter
        for bad in ["NaN", "inf", "-inf", "-4", "0"] {
            let RetryDelay::After(delay) = retry_delay_seconds(Some(bad), 1, &defaults) else {
                panic!("{bad}");
            };
            assert!((2.0..=2.5).contains(&delay), "{bad}: {delay}");
        }
        // longer than the 60 s maximum: as asked, for the calls that wait so long
        let RetryDelay::TooLong { asked, delay } = retry_delay_seconds(Some("120"), 1, &defaults)
        else {
            panic!("120");
        };
        assert_eq!(asked, 120.0);
        assert!((120.0..=150.0).contains(&delay), "{delay}");
        // never earlier than asked, at most 25% later, never past the maximum
        let RetryDelay::After(delay) = retry_delay_seconds(Some("7"), 1, &defaults) else {
            panic!("7");
        };
        assert!((7.0..=8.75).contains(&delay), "{delay}");
        let RetryDelay::After(delay) = retry_delay_seconds(Some("59"), 1, &defaults) else {
            panic!("59");
        };
        assert!((59.0..=60.0).contains(&delay), "{delay}");
    }

    #[test]
    fn model_configuration_has_no_default_temperature_or_total_deadline() {
        let config = serde_json::json!({"model": "gpt-4.1", "api_key": "k", "base_url": "http://127.0.0.1:9"});
        assert!(crate::config::model_backend_from_config(&config, None).is_ok());
        let model = ProviderModel::new(
            "openai_chat".into(),
            "m".into(),
            "http://127.0.0.1:9".into(),
            "k".into(),
            None,
        );
        assert_eq!(model.temperature, None);
        assert_eq!(model.retry_attempts, 5);
        let body = model
            .request_body(
                &[crate::wire::WireMessage::text("user", "hi")],
                &[],
                None,
                None,
                &crate::effort::Thinking::None,
            )
            .unwrap();
        assert!(body.get("temperature").is_none(), "{body}");
        assert!(body.get("top_p").is_none());
    }

    #[test]
    fn an_effort_gemini_or_anthropic_does_not_accept_fails_at_configuration() {
        for provider in ["gemini", "anthropic"] {
            let config = serde_json::json!({
                "model": "m", "provider": provider, "api_key": "k", "reasoning_effort": "extreme"
            });
            let error = crate::config::model_backend_from_config(&config, None)
                .err()
                .expect("rejected");
            assert!(
                error.contains("extreme") && error.contains("xhigh"),
                "{error}"
            );
        }
        let config = serde_json::json!({
            "model": "m", "provider": "openai_chat", "api_key": "k", "reasoning_effort": "extreme"
        });
        assert!(crate::config::model_backend_from_config(&config, None).is_ok());
    }

    #[test]
    fn anthropic_prompt_caching_defaults_on_for_anthropic_only() {
        let anthropic = ProviderModel::new(
            "anthropic".into(),
            "m".into(),
            "http://x".into(),
            "k".into(),
            None,
        );
        let body = anthropic
            .request_body(
                &[
                    crate::wire::WireMessage::text("system", "sys"),
                    crate::wire::WireMessage::text("user", "hi"),
                ],
                &[],
                None,
                Some(1024),
                &crate::effort::Thinking::None,
            )
            .unwrap();
        assert!(body.to_string().contains("cache_control"), "{body}");
        let config = serde_json::json!({"model": "gpt-4.1", "api_key": "k", "anthropic_prompt_caching": true});
        assert!(
            crate::config::model_backend_from_config(&config, None)
                .unwrap()
                .cost_rate_requirements()
                .len()
                == 1
        );
        let chat = ProviderModel::new(
            "openai_chat".into(),
            "m".into(),
            "http://x".into(),
            "k".into(),
            None,
        )
        .with_anthropic_prompt_caching(true);
        assert!(chat
            .request_body(&[], &[], None, None, &crate::effort::Thinking::None)
            .is_ok());
    }
}

mod bad_request_classification {
    use crate::provider::{classify_bad_request, BadRequest};

    /// One real error body per server family the recoveries are meant for.
    #[test]
    fn context_and_length_errors_of_each_server_family_are_recognised() {
        for (server, body, expected) in [
            (
                "OpenAI",
                r#"{"error":{"message":"This model's maximum context length is 128000 tokens. However, your messages resulted in 130000 tokens.","type":"invalid_request_error","code":"context_length_exceeded"}}"#,
                BadRequest::Context,
            ),
            (
                "Anthropic",
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 210000 tokens > 200000 maximum"}}"#,
                BadRequest::Context,
            ),
            (
                "llama.cpp",
                r#"{"error":{"code":400,"message":"request (9000 tokens) exceeds the available context size (8192 tokens), try increasing it","type":"exceed_context_size_error"}}"#,
                BadRequest::Context,
            ),
            (
                "vLLM",
                r#"{"object":"error","message":"This model's maximum context length is 32768 tokens. However, you requested 40000 tokens (30000 in the messages, 10000 in the completion). Please reduce the length of the messages or completion.","type":"BadRequestError","code":400}"#,
                BadRequest::Context,
            ),
            (
                "TGI",
                r#"{"error":"Input validation error: `inputs` tokens + `max_new_tokens` must be <= 4096. Given: 3000 `inputs` tokens and 2000 `max_new_tokens`","error_type":"validation"}"#,
                BadRequest::Length,
            ),
            (
                "Vertex (Gemini)",
                r#"{"error":{"code":400,"message":"Unable to submit request because it has a maxOutputTokens value of 100000 but the supported range is from 1 (inclusive) to 65537 (exclusive). Update the value and try again.","status":"INVALID_ARGUMENT"}}"#,
                BadRequest::Length,
            ),
            (
                "Anthropic",
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"max_tokens: 200000 > 128000, which is the maximum allowed number of output tokens for claude-opus-5-5"}}"#,
                BadRequest::Length,
            ),
            (
                "FastAPI / pydantic",
                r#"{"detail":[{"type":"extra_forbidden","loc":["body","max_completion_tokens"],"msg":"Extra inputs are not permitted"}]}"#,
                BadRequest::MaxCompletionTokensRejected,
            ),
            (
                "FastAPI / pydantic",
                r#"{"detail":[{"type":"extra_forbidden","loc":["body","stream_options"],"msg":"Extra inputs are not permitted"}]}"#,
                BadRequest::StreamOptionsRejected,
            ),
            (
                "llama.cpp (b6900)",
                r#"{"error":{"code":400,"message":"the request exceeds the available context size, try increasing it","type":"exceed_context_size_error","n_prompt_tokens":9000,"n_ctx":8192}}"#,
                BadRequest::Context,
            ),
            (
                "llama.cpp (slot)",
                r#"{"error":{"code":400,"message":"input (9000 tokens) is larger than the max context size (8192 tokens). skipping","type":"exceed_context_size_error"}}"#,
                BadRequest::Context,
            ),
            (
                "vLLM (current)",
                r#"{"error":{"message":"This model's maximum context length is 32768 tokens. However, your prompt contains at least 40000 input tokens, which exceeds this limit even without any output tokens. Please reduce the length of the input prompt.","type":"BadRequestError","param":null,"code":400}}"#,
                BadRequest::Context,
            ),
            (
                "TGI (prompt alone)",
                r#"{"error":"Input validation error: `inputs` must have less than 4096 tokens. Given: 5000","error_type":"validation"}"#,
                BadRequest::Context,
            ),
            (
                "TGI (limit alone)",
                r#"{"error":"Input validation error: `max_new_tokens` must be <= 2048. Given: 8192","error_type":"validation"}"#,
                BadRequest::Length,
            ),
            (
                "Gemini",
                r#"{"error":{"code":400,"message":"The input token count (1200000) exceeds the maximum number of tokens allowed (1048576).","status":"INVALID_ARGUMENT"}}"#,
                BadRequest::Context,
            ),
            (
                "Vertex (Gemini, at the limit)",
                r#"{"error":{"code":400,"message":"Unable to submit request because it has a maxOutputTokens value of 65536 but the supported range is from 1 (inclusive) to 65536 (exclusive). Update the value and try again.","status":"INVALID_ARGUMENT"}}"#,
                BadRequest::Length,
            ),
            (
                "OpenAI (a model without encrypted reasoning)",
                r#"{"error":{"message":"Encrypted content is not supported with this model.","type":"invalid_request_error","param":"include","code":null}}"#,
                BadRequest::EncryptedIncludeRejected,
            ),
            (
                "OpenAI (o-series)",
                r#"{"error":{"message":"Unsupported parameter: 'parallel_tool_calls' is not supported with this model.","type":"invalid_request_error","param":"parallel_tool_calls","code":"unsupported_parameter"}}"#,
                BadRequest::ParallelToolCallsRejected,
            ),
            (
                "Azure (older API version)",
                r#"{"error":{"message":"Unrecognized request argument supplied: parallel_tool_calls","type":"invalid_request_error","param":null,"code":null}}"#,
                BadRequest::ParallelToolCallsRejected,
            ),
            (
                "Gemini behind a gateway",
                r#"{"error":{"code":400,"message":"Invalid JSON payload received. Unknown name \"parallel_tool_calls\" at 'generation_config': Cannot find field.","status":"INVALID_ARGUMENT"}}"#,
                BadRequest::ParallelToolCallsRejected,
            ),
            (
                "Anthropic",
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.3.content.0: Invalid `signature` in `thinking` block. The block is bound to a different conversation. Remove the block, or set `thinking.block_binding.prefix_mismatch_behavior` to \"drop_block\"."}}"#,
                BadRequest::ThinkingUnbound,
            ),
            (
                "Anthropic",
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.1.content.0: unexpected field"}}"#,
                BadRequest::Other,
            ),
        ] {
            assert_eq!(classify_bad_request(body), expected, "{server}: {body}");
        }
    }
}

/// Two and three messages of the user in a row, as a failed turn's prompt and messages given to a
/// running turn leave them, also right after a tool result.
mod user_messages_in_a_row {
    use crate::wire::WireMessage;
    use crate::{proto_anthropic, proto_chat, proto_gemini, proto_responses};
    use serde_json::{json, Value};

    const WORDS: [&str; 3] = ["one", "two", "three"];

    /// A call, its result, and then `count` messages of the user.
    fn conversation(count: usize) -> Vec<WireMessage> {
        let mut reply = WireMessage::new("assistant");
        reply.tool_calls = vec![crate::types::ToolCall {
            id: "c1".into(),
            name: "look".into(),
            arguments: json!({}),
        }];
        let mut result = WireMessage::text("tool", "seen");
        result.tool_call_id = Some("c1".into());
        result.name = Some("look".into());
        let mut messages = vec![WireMessage::text("user", "go"), reply, result];
        messages.extend(WORDS[..count].iter().map(|w| WireMessage::text("user", *w)));
        messages
    }

    fn roles(messages: &[Value]) -> Vec<&str> {
        messages
            .iter()
            .map(|m| m["role"].as_str().unwrap_or("-"))
            .collect()
    }

    #[test]
    fn a_chat_provider_gets_each_of_them_after_the_result() {
        for count in [2, 3] {
            let sent = proto_chat::messages_json(&conversation(count));
            assert_eq!(roles(&sent)[..3], ["user", "assistant", "tool"]);
            let after: Vec<Value> = WORDS[..count]
                .iter()
                .map(|word| json!({"role": "user", "content": word}))
                .collect();
            assert_eq!(sent[3..], after);
        }
    }

    /// Its roles alternate, and a turn that answers calls begins with the results.
    #[test]
    fn anthropic_gets_them_as_one_turn_that_begins_with_the_result() {
        for count in [2, 3] {
            let sent = proto_anthropic::messages_json(&conversation(count));
            assert_eq!(roles(&sent), ["user", "assistant", "user"]);
            let content = sent[2]["content"].as_array().unwrap();
            assert_eq!(content[0]["type"], "tool_result");
            let texts: Vec<_> = content[1..].iter().map(|b| b["text"].clone()).collect();
            assert_eq!(texts, WORDS[..count]);
        }
    }

    /// The content after a call holds one response per call and nothing else.
    #[test]
    fn gemini_gets_the_result_alone_and_then_the_messages() {
        for count in [2, 3] {
            let sent = proto_gemini::contents_json(&conversation(count), true);
            assert_eq!(roles(&sent)[..3], ["user", "model", "user"]);
            let result = sent[2]["parts"].as_array().unwrap();
            assert_eq!(result.len(), 1);
            assert!(result[0]["functionResponse"].is_object());
            let after: Vec<Value> = WORDS[..count]
                .iter()
                .map(|word| json!({"role": "user", "parts": [{"text": word}]}))
                .collect();
            assert_eq!(sent[3..], after);
        }
    }

    #[test]
    fn the_responses_api_gets_each_of_them_as_an_item_after_the_output() {
        for count in [2, 3] {
            let sent = proto_responses::input_items(&conversation(count));
            let from = sent.len() - count;
            assert_eq!(sent[from - 1]["type"], "function_call_output");
            assert_eq!(roles(&sent[from..]), vec!["user"; count]);
            let texts: Vec<_> = sent[from..].iter().map(|m| m["content"].clone()).collect();
            assert_eq!(texts, WORDS[..count]);
        }
    }
}

#[tokio::test]
async fn a_decision_argument_of_a_wrong_type_names_no_default_model() {
    for args in [
        serde_json::json!(5),
        serde_json::json!({"model": 123, "text": "t", "questions": []}),
        serde_json::json!({"provider": 5, "text": "t", "questions": []}),
        serde_json::json!({"base_url": 5, "text": "t", "questions": []}),
        serde_json::json!({"api_key": 5, "text": "t", "questions": []}),
    ] {
        let error = crate::decisions::decide_from_args_async(&args)
            .await
            .expect_err("wrong arguments were taken");
        assert!(
            error.ends_with("must be a string") || error.ends_with("an object of arguments"),
            "{args}: {error}"
        );
    }
}
