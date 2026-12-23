//! Builds the provider model of a run from the resolved settings.

use crate::config::RunSettings;
use ish_models::{ModelBackend, ProviderModel};
use std::sync::Arc;

/// Temperature ish sends: none unless the caller sets one (A.3), and `ish code` has no flag for it.
// ish-setting: temperature
pub const SENT_TEMPERATURE: Option<f64> = None;

pub fn build_model(settings: &RunSettings) -> Arc<dyn ModelBackend> {
    Arc::new(provider_model(settings))
}

/// The model with the run's settings.
pub fn provider_model(settings: &RunSettings) -> ProviderModel {
    ProviderModel::new(
        settings.provider_api.provider().to_string(),
        // ish-setting: model
        // Passed as given: no `openai:`/`anthropic:`/`gemini:` prefix is stripped here.
        settings.model.clone(),
        settings.base_url.clone(),
        settings.api_key.to_string(),
        SENT_TEMPERATURE,
    )
    .with_reasoning_effort(settings.effort.clone())
    // The caller's values only: the model layer applies its table to what the caller left unset.
    .with_max_output_tokens(settings.caller_max_output_tokens)
    .with_context_window_tokens(settings.caller_context_window.map(|w| w as u64))
    .with_images(settings.caller_images)
}
