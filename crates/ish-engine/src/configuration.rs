//! The configuration an agent definition resolves to: every setting of its runs with the default Rust applies where the
//! caller set nothing. One document for every SDK, so "the same defaults everywhere" is checked against one golden.

use crate::config::RunnerConfig;
use crate::models::settings::ModelSettings;
use crate::presets::{resolved_configuration, Preset, ToolToggles};
use serde_json::{json, Value};

/// What a definition fixes outside its [`RunnerConfig`].
pub struct Definition {
    pub name: String,
    /// The preset as the caller named it; `None`: the generic default.
    pub preset: Option<String>,
    pub system_prompt: String,
    /// Every tool the model sees, in order.
    pub tools: Vec<String>,
    /// `None`: no cap.
    pub max_turns: Option<usize>,
    pub max_depth: i64,
    pub shell: Option<Shell>,
    pub read_only: bool,
    pub isolated: bool,
}

/// The shell the run's `bash` tool uses.
pub struct Shell {
    pub default_timeout_seconds: f64,
}

/// The resolved configuration of a run of `definition` with `config` on the models `models`.
pub fn run_configuration(
    definition: &Definition,
    config: &RunnerConfig,
    models: &[ModelSettings],
) -> Value {
    // The output caps and the shell's rules are those of the preset table, which is the same for every preset.
    let table = resolved_configuration(
        Preset::Coding,
        false,
        definition.isolated,
        &ToolToggles::default(),
    );
    let shell = definition.shell.as_ref().map(|shell| {
        let mut value = table["shell"].clone();
        value["default_timeout_seconds"] = json!(shell.default_timeout_seconds);
        value
    });
    json!({
        "name": definition.name,
        "preset": definition.preset.as_deref().unwrap_or(Preset::Generic.as_str()),
        "system_prompt": definition.system_prompt,
        "tools": definition.tools,
        "read_only": definition.read_only,
        "isolated": definition.isolated,
        "shell": shell,
        "output_cap": table["output_cap"],
        "max_tool_result_chars": config.max_tool_result_chars,
        "max_turns": definition.max_turns,
        "max_depth": definition.max_depth,
        "compaction": config.compaction,
        "compaction_ceiling": config.compaction_ceiling,
        "context_window_tokens": config.context_window_tokens,
        "context_max_output_tokens": config.context_max_output_tokens,
        "kept_images": crate::compaction::KEPT_IMAGES,
        "finish_gate": config.finish_gate,
        "enable_circuit_breaker": config.enable_circuit_breaker,
        "circuit_breaker_threshold": config.circuit_breaker_threshold,
        "max_cost_usd": config.max_cost_usd,
        "max_total_tokens": config.max_total_tokens,
        "on_budget_exceeded": config.on_budget_exceeded,
        "max_unfolded_calls": config.max_unfolded_calls,
        "structured_output_retries": config.structured_output_retries,
        "models": models,
    })
}
