use super::ModelError;
use reqwest::header::HeaderMap;
use serde_json::Value;

pub fn provider_reported_cost(
    body: Option<&Value>,
    headers: &HeaderMap,
) -> Result<Option<f64>, ModelError> {
    let json_cost = body
        .and_then(|value| value.pointer("/usage/cost"))
        .filter(|value| !value.is_null())
        .map(|value| {
            value
                .as_f64()
                .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
                .ok_or_else(|| {
                    ModelError::InvalidProviderAccounting(
                        "usage.cost must be a finite non-negative number".into(),
                    )
                })
        })
        .transpose()?;
    let header_cost = headers
        .get("x-litellm-response-cost")
        .map(|value| {
            value
                .to_str()
                .ok()
                .and_then(|value| value.parse::<f64>().ok())
                .ok_or_else(|| {
                    ModelError::InvalidProviderAccounting(
                        "x-litellm-response-cost must be a finite non-negative number".into(),
                    )
                })
        })
        .transpose()?;
    for (source, cost) in [
        ("usage.cost", json_cost),
        ("x-litellm-response-cost", header_cost),
    ] {
        if cost.is_some_and(|cost| !cost.is_finite() || cost < 0.0) {
            return Err(ModelError::InvalidProviderAccounting(format!(
                "{source} must be a finite non-negative number"
            )));
        }
    }
    Ok(json_cost.or(header_cost))
}

pub(super) fn gemini_completion_tokens(usage: &Value) -> Option<u64> {
    let candidate_tokens = usage.get("candidatesTokenCount").and_then(Value::as_u64);
    let thought_tokens = usage.get("thoughtsTokenCount").and_then(Value::as_u64);
    if candidate_tokens.is_none() && thought_tokens.is_none() {
        return None;
    }
    Some(
        candidate_tokens
            .unwrap_or(0)
            .saturating_add(thought_tokens.unwrap_or(0)),
    )
}

/// Anthropic reports uncached, cache-read, and cache-creation input tokens as
/// separate usage fields. Include all reported input tokens in the common
/// prompt-token total used by limits and estimates.
pub(super) fn anthropic_prompt_tokens(usage: &Value) -> Option<u64> {
    let input_tokens = usage.get("input_tokens").and_then(Value::as_u64);
    let cache_read_tokens = usage.get("cache_read_input_tokens").and_then(Value::as_u64);
    let cache_creation_tokens = usage
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64);
    if input_tokens.is_none() && cache_read_tokens.is_none() && cache_creation_tokens.is_none() {
        return None;
    }
    Some(
        input_tokens
            .unwrap_or(0)
            .saturating_add(cache_read_tokens.unwrap_or(0))
            .saturating_add(cache_creation_tokens.unwrap_or(0)),
    )
}

pub(super) fn anthropic_cache_tokens(usage: &Value) -> (u64, u64) {
    (
        usage
            .get("cache_read_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        usage
            .get("cache_creation_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    )
}

pub(super) fn openai_chat_cached_tokens(usage: &Value) -> u64 {
    usage
        .pointer("/prompt_tokens_details/cached_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

pub(super) fn openai_responses_cached_tokens(usage: &Value) -> u64 {
    usage
        .pointer("/input_tokens_details/cached_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0)
}
