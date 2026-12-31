use serde_json::Value;

// The settings record (`ish code settings`) points each default at the first
// line below that names it; the values live in `presets.rs` (the `coding`
// preset, `resolved_configuration`) and `config.rs` (`impl Default`).
// ish-setting: compaction
// ish-setting: compaction_ceiling
// ish-setting: finish_gate
// ish-setting: enable_circuit_breaker
// ish-setting: circuit_breaker_threshold
// ish-setting: max_turns
// ish-setting: tool_toggles
// ish-setting: context_window_tokens
// ish-setting: context_max_output_tokens

/// Whether the `preset` of an agent request, when it has one, is one ish has.
pub fn check_preset(options: &Value) -> Result<(), String> {
    let preset = match options.get("preset") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) => Some(name.as_str()),
        Some(_) => return Err("preset must be a string or None".into()),
    };
    crate::presets::Preset::parse(preset).map(|_| ())
}

/// Apply shared agent preset defaults to a JSON agent request or runner config.
///
/// `nano` is `max_turns` of at most 10 with compaction on. `coding` leaves
/// `max_turns` unset (no turn cap); the caller can still set one. An unknown
/// name is refused.
pub fn apply_agent_preset(options: &mut Value) -> Result<(), String> {
    check_preset(options)?;
    let preset = options.get("preset").and_then(Value::as_str);
    if preset != Some("nano") {
        return Ok(());
    }
    let object = options
        .as_object_mut()
        .ok_or_else(|| "Agent preset options must be a JSON object".to_string())?;
    object.insert("compaction".into(), Value::Bool(true));
    // A value that is no turn count is left for the run to refuse.
    let max_turns = match object.get("max_turns") {
        None | Some(Value::Null) => Some(20),
        Some(value) => value.as_u64(),
    };
    if let Some(max_turns) = max_turns {
        object.insert("max_turns".into(), Value::from(max_turns.min(10)));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::apply_agent_preset;
    use crate::barrier::ArtifactBarrierConfig;
    use crate::models::MockModel;
    use crate::runner::CoreRunner;
    use crate::types::ModelResponse;
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn nano_preset_is_ten_turns_at_most_with_compaction_on() {
        let mut options = json!({"preset":"nano", "max_turns":18, "compaction":false});
        apply_agent_preset(&mut options).unwrap();
        assert_eq!(options["max_turns"], 10);
        assert_eq!(options["compaction"], true);
        for removed in [
            "auto_virtualize",
            "tombstone_observations",
            "virtualize_threshold",
            "tombstone_threshold",
        ] {
            assert!(options.get(removed).is_none(), "{removed}");
        }
    }

    #[test]
    fn nano_preset_preserves_lower_turn_limits_and_an_unknown_preset_is_refused() {
        let mut low = json!({"preset":"nano", "max_turns":4});
        apply_agent_preset(&mut low).unwrap();
        assert_eq!(low["max_turns"], 4);

        let mut unknown = json!({"preset":"future", "max_turns":18});
        let error = apply_agent_preset(&mut unknown).unwrap_err();
        assert!(error.contains("future"), "{error}");
        assert!(apply_agent_preset(&mut json!({"preset": 3})).is_err());
        assert!(apply_agent_preset(&mut json!({"preset": null})).is_ok());
        let config = crate::config::RunnerConfig::from_json(r#"{"preset":"future"}"#);
        assert!(config.request_config_error.is_some());
    }

    #[test]
    fn runner_config_applies_shared_nano_defaults() {
        let config = crate::config::RunnerConfig::from_json(
            r#"{"preset":"nano","max_turns":20,"compaction":false}"#,
        );
        assert_eq!(config.max_turns, 10);
        assert!(config.compaction);
        assert!(config.wal_logger.is_some());
    }

    #[test]
    fn sovereign_defaults_to_local_masking_and_memory_persistence() {
        let config = crate::config::RunnerConfig::from_json(r#"{"sovereign":true}"#);
        assert!(config.secret_masker.is_some());
        assert!(config.wal_logger.is_some());

        let explicit = crate::config::RunnerConfig::from_json(
            r#"{"sovereign":false,"known_secrets":["known-token"]}"#,
        );
        assert!(explicit.secret_masker.is_some());
        assert!(explicit.wal_logger.is_none());
    }

    #[tokio::test]
    async fn sovereign_run_records_trace_and_spans_in_memory() {
        let mut config = crate::config::RunnerConfig::from_json(r#"{"sovereign":true}"#);
        let logger = config.wal_logger.clone().expect("sovereign logger");
        assert_eq!(logger.wal_mode(), crate::persistence::WalMode::Memory);
        config.agent_name = "sovereign-fixture".into();
        let model = Arc::new(MockModel::new(vec![ModelResponse {
            content: Some("completed".into()),
            tool_calls: Vec::new(),
            prompt_tokens: 2,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: 1,
            reasoning_tokens: 0,
            total_tokens: 3,
            latency_ms: 0.0,
            provider: Some("fixture".into()),
            model: Some("fixture-model".into()),
            estimated_cost_usd: Some(0.0),
            cost_rate_provenance: None,
        }]));
        let runner = CoreRunner::with_config(
            model,
            Vec::new(),
            2,
            ArtifactBarrierConfig::default(),
            config,
        );

        let result = runner
            .run(
                "sovereign_trace_fixture".into(),
                None,
                "record this run".into(),
            )
            .await
            .expect("mock run succeeds");

        let traces = logger.list_traces(10).expect("list in-memory traces");
        assert_eq!(traces.len(), 1);
        assert_eq!(traces[0].0, "sovereign_trace_fixture");
        assert_eq!(traces[0].1, "sovereign-fixture");
        assert_eq!(traces[0].2, "completed");
        let spans = logger
            .list_spans(&result.trace_id)
            .expect("list in-memory spans");
        assert_eq!(spans.len(), 2, "run and model spans are persisted");
        assert!(spans.iter().any(|span| span.3 == "agent_run"));
        assert!(spans.iter().any(|span| span.3 == "model"));
    }
}
