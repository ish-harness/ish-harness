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
        use crate::transport::{retry_delay_seconds, TransportOptions};
        let defaults = TransportOptions::default();
        // an unusable Retry-After falls back to base * 2^attempt (1 s base) plus up to 25% jitter
        for bad in ["NaN", "inf", "-inf", "-4", "0"] {
            let delay = retry_delay_seconds(Some(bad), 1, &defaults);
            assert!((2.0..=2.5).contains(&delay), "{bad}: {delay}");
        }
        assert_eq!(retry_delay_seconds(Some("120"), 1, &defaults), 60.0);
        assert_eq!(retry_delay_seconds(Some("7"), 1, &defaults), 7.0);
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
