use crate::{ModelBackend, ModelCascade, ProviderModel};
use ish_data_plane::types::CostRateProvenance;
use serde_json::Value;
use std::sync::Arc;

/// Resolve a provider when a caller supplies only a model name or endpoint.
/// Explicit provider values remain authoritative; SDKs use this shared helper
/// instead of maintaining their own model-name routing rules.
pub fn infer_provider(model: &str, base_url: Option<&str>) -> &'static str {
    if base_url.is_some_and(|url| url.to_ascii_lowercase().contains("responses")) {
        return "openai_responses";
    }
    let model = model.to_ascii_lowercase();
    if model.contains("claude") {
        "anthropic"
    } else if model.contains("gemini") {
        "gemini"
    } else {
        "openai_chat"
    }
}

/// Resolve a caller's explicit provider override or infer it from the model
/// name and endpoint. This is also used by language bindings that need to
/// choose a provider-specific host adapter.
pub fn resolve_provider(
    provider: Option<&str>,
    model: &str,
    base_url: Option<&str>,
) -> Result<&'static str, String> {
    match provider {
        Some("openai_chat") => Ok("openai_chat"),
        Some("openai_responses") => Ok("openai_responses"),
        Some("anthropic") => Ok("anthropic"),
        Some("gemini") => Ok("gemini"),
        Some(value) => Err(format!("Unsupported model provider '{value}'")),
        None => Ok(infer_provider(model, base_url)),
    }
}

/// The provider prefixes of a `provider:name` model string, and the provider each one names. `openai` is the OpenAI chat wire
/// (the Responses wire when `base_url` names it, as for an unprefixed name); the others are the provider names themselves.
const MODEL_PREFIXES: [&str; 5] = [
    "openai",
    "openai_chat",
    "openai_responses",
    "anthropic",
    "gemini",
];

/// Parse a model string: `provider:name` (a prefix from [`MODEL_PREFIXES`]) or a bare name whose provider is inferred from the
/// name and `base_url` ([`infer_provider`]). Returns the provider and the model name without the prefix. Any other text before a
/// colon is part of the name (`llama3:8b`).
pub fn parse_model_string<'a>(
    model: &'a str,
    base_url: Option<&str>,
) -> Result<(&'static str, &'a str), String> {
    if model.trim().is_empty() {
        return Err("model must not be empty".to_string());
    }
    if let Some((prefix, name)) = model.split_once(':') {
        if MODEL_PREFIXES.contains(&prefix) {
            if name.trim().is_empty() {
                return Err(format!("model '{model}' names a provider but no model"));
            }
            let provider = match prefix {
                "openai" => resolve_provider(None, "gpt", base_url)?,
                other => resolve_provider(Some(other), name, base_url)?,
            };
            return Ok((provider, name));
        }
    }
    Ok((infer_provider(model, base_url), model))
}

/// The environment variables that point a provider's calls at another endpoint, in lookup order.
pub fn base_url_env_names(provider: &str) -> &'static [&'static str] {
    match provider {
        "anthropic" => &["ANTHROPIC_BASE_URL"],
        "gemini" => &["GEMINI_BASE_URL"],
        _ => &["OPENAI_BASE_URL", "AZURE_AI_ENDPOINT"],
    }
}

/// The endpoint of a model given no base_url: the provider's environment variable (the first one
/// set and not empty), else the provider's own endpoint. Read when the model is built for a run,
/// so every SDK sees the same default.
pub fn default_base_url_from_env(provider: &str) -> String {
    default_base_url_with(provider, &|name| std::env::var(name).ok())
}

/// [`default_base_url_from_env`] reading variables through `lookup`.
pub fn default_base_url_with(provider: &str, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    base_url_env_names(provider)
        .iter()
        .find_map(|name| lookup(name).filter(|value| !value.is_empty()))
        .map(|url| url.trim_end_matches('/').to_owned())
        .unwrap_or_else(|| default_base_url(provider).to_owned())
}

pub fn default_base_url(provider: &str) -> &'static str {
    match provider {
        "anthropic" => "https://api.anthropic.com/v1",
        "gemini" => "https://generativelanguage.googleapis.com/v1beta",
        _ => "https://api.openai.com/v1",
    }
}

/// The environment variables holding a provider's API key, in lookup order.
pub fn api_key_env_names(provider: &str) -> &'static [&'static str] {
    match provider {
        "anthropic" => &["ANTHROPIC_API_KEY"],
        "gemini" => &["GEMINI_API_KEY"],
        _ => &["OPENAI_API_KEY", "AZURE_AI_KEY"],
    }
}

/// The configuration error of a model call with no API key to the provider's own endpoint (a
/// custom base_url, such as a local or proxy server, may need none). Checked before each request.
pub fn missing_api_key_error(provider: &str, base_url: &str, api_key: &str) -> Option<String> {
    (api_key.is_empty() && base_url.trim_end_matches('/') == default_base_url(provider)).then(
        || {
            format!(
                "no API key for provider '{provider}': pass api_key or set {}",
                api_key_env_names(provider).join(" or ")
            )
        },
    )
}

/// The API key from the provider's environment variables (the first one set and not empty), read
/// when the model is built for a run; empty when none is set.
pub fn default_api_key(provider: &str) -> String {
    default_api_key_with(provider, &|name| std::env::var(name).ok())
}

/// [`default_api_key`] reading variables through `lookup`.
pub fn default_api_key_with(provider: &str, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    api_key_env_names(provider)
        .iter()
        .find_map(|name| lookup(name).filter(|value| !value.is_empty()))
        .unwrap_or_default()
}

/// The endpoint and key of a call to `provider`: what the request gave, else the provider's environment
/// variables (and its own endpoint). The one resolver of every operation that calls a model provider
/// (`model.generate`, `model.decide`, an agent run), so an unset option means the same everywhere.
pub fn resolve_endpoint(
    provider: &str,
    base_url: Option<&str>,
    api_key: Option<&str>,
) -> (String, String) {
    resolve_endpoint_with(provider, base_url, api_key, &|name| {
        std::env::var(name).ok()
    })
}

/// [`resolve_endpoint`] reading the provider's variables through `lookup`.
pub fn resolve_endpoint_with(
    provider: &str,
    base_url: Option<&str>,
    api_key: Option<&str>,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> (String, String) {
    let base_url = base_url
        .map(str::to_owned)
        .unwrap_or_else(|| default_base_url_with(provider, lookup));
    let api_key = api_key
        .filter(|key| !key.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| default_api_key_with(provider, lookup));
    (base_url, api_key)
}

/// The credentials of every model configured anywhere in `value` (an agent's definition: its model,
/// the fallbacks, the models of its subagents): the keys, those in a base URL and in the headers,
/// also when they come from the provider's variables.
pub fn secrets_in(value: &Value) -> Vec<String> {
    fn walk(value: &Value, found: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                let text = |key: &str| map.get(key).and_then(Value::as_str);
                let name = text("name").or_else(|| text("model")).unwrap_or("");
                let (key, url) = (text("api_key"), text("base_url"));
                let headers = map.get("extra_headers").filter(|value| !value.is_null());
                if key.is_some()
                    || url.is_some()
                    || headers.is_some()
                    || map.contains_key("provider")
                {
                    let provider = resolve_provider(text("provider"), name, url);
                    let provider = provider.unwrap_or("openai_chat");
                    let (url, key) = resolve_endpoint(provider, url, key);
                    let headers = crate::transport::parse_gateway_headers(headers);
                    let headers = headers.unwrap_or_default();
                    for secret in crate::transport::request_secrets(&url, &key, &headers) {
                        if !found.contains(&secret) {
                            found.push(secret);
                        }
                    }
                }
                map.values().for_each(|value| walk(value, found));
            }
            Value::Array(items) => items.iter().for_each(|item| walk(item, found)),
            _ => {}
        }
    }
    let mut found = Vec::new();
    walk(value, &mut found);
    // What a model adds to its request bodies, which a reply or a log of them could repeat.
    let mut bodies = Vec::new();
    crate::extra::each_body_member(&mut value.clone(), true, &mut |member| {
        bodies.push(member.clone())
    });
    let bodies: Vec<Option<&Value>> = bodies.iter().map(Some).collect();
    let headers = Default::default();
    for secret in crate::transport::request_secrets_with("", "", &headers, &bodies) {
        if !found.contains(&secret) {
            found.push(secret);
        }
    }
    found
}

/// `temperature`: unset, or a finite number.
pub(crate) fn optional_temperature(config: &Value) -> Result<Option<f64>, String> {
    match config.get("temperature") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_f64()
            .filter(|number| number.is_finite())
            .map(Some)
            .ok_or_else(|| "ModelConfigurationError: temperature must be a finite number".into()),
    }
}

/// The configuration error of a base URL no request can be sent to: anything but an `http://` or
/// `https://` URL with a host (`localhost:8080/v1` parses as a URL of scheme `localhost`). The
/// text does not repeat the value, which can hold a password (`user:password@proxy:8080/v1`).
pub(crate) fn base_url_error(base_url: &str) -> Option<&'static str> {
    let usable = reqwest::Url::parse(base_url.trim())
        .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.has_host());
    (!usable).then_some("base_url must be an http:// or https:// URL with a host")
}

/// A Gemini model id as the request path takes it: the API also writes a model as `models/<id>`,
/// and the path already has that `models/`.
pub(crate) fn gemini_model_id(model: &str) -> &str {
    let model = model.trim();
    model.strip_prefix("models/").unwrap_or(model)
}

/// `timeout` (seconds): unset, or a positive finite number.
pub(crate) fn optional_timeout(config: &Value) -> Result<Option<f64>, String> {
    match config.get("timeout") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_f64()
            .filter(|number| number.is_finite() && *number > 0.0)
            .map(Some)
            .ok_or_else(|| {
                "ModelConfigurationError: timeout must be a positive finite number".into()
            }),
    }
}

/// `retry_attempts`: unset, or a non-negative integer (more than 10 counts as 10).
pub(crate) fn optional_retry_attempts(config: &Value) -> Result<Option<u32>, String> {
    match config.get("retry_attempts") {
        None | Some(Value::Null) => Ok(None),
        Some(value) if value.is_i64() && !value.is_u64() => {
            Err("ModelConfigurationError: retry_attempts must not be negative".into())
        }
        Some(value) => value
            .as_u64()
            .map(|attempts| attempts.min(10) as u32)
            .map(Some)
            .ok_or_else(|| "ModelConfigurationError: retry_attempts must be an integer".into()),
    }
}

/// The member `field` of `config` as `read` takes it: `None` when it is unset or null. A value of another type is
/// refused; the message names the field and the type, never the value.
fn optional<'a, T>(
    config: &'a Value,
    field: &str,
    expected: &str,
    read: impl FnOnce(&'a Value) -> Option<T>,
) -> Result<Option<T>, String> {
    match config.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => read(value)
            .map(Some)
            .ok_or_else(|| format!("ModelConfigurationError: {field} must be {expected}")),
    }
}

fn optional_string<'a>(config: &'a Value, field: &str) -> Result<Option<&'a str>, String> {
    optional(config, field, "a string", Value::as_str)
}

fn optional_bool(config: &Value, field: &str) -> Result<Option<bool>, String> {
    optional(config, field, "true or false", Value::as_bool)
}

fn optional_number(config: &Value, field: &str) -> Result<Option<f64>, String> {
    optional(config, field, "a number", Value::as_f64)
}

/// Construct the provider backend described by an agent model JSON value.
///
/// A request-level timeout overrides the single-provider model timeout. In a
/// cascade it is the limit of each member that sets none (of each member, not of
/// the cascade as a whole); a member's own stays. Provider request
/// construction and fallback behavior remain in the model layer.
pub fn model_backend_from_config(
    config: &Value,
    request_timeout_seconds: Option<f64>,
) -> Result<Arc<dyn ModelBackend>, String> {
    if let Some(providers) = optional(config, "providers", "an array", Value::as_array)? {
        if providers.is_empty() {
            return Err("ModelConfigurationError: providers must not be empty".into());
        }
        let beside = config.as_object().into_iter().flatten();
        let mut beside = beside.filter(|(key, value)| *key != "providers" && !value.is_null());
        if let Some((key, _)) = beside.next() {
            return Err(format!(
                "ModelConfigurationError: {key} is not read beside providers: set it on each member"
            ));
        }
        let providers = providers
            .iter()
            .enumerate()
            .map(|(index, provider)| {
                if !provider.is_object() {
                    return Err(format!(
                        "ModelConfigurationError: providers[{index}] must be an object"
                    ));
                }
                if provider.get("providers").is_some_and(|inner| !inner.is_null()) {
                    return Err(format!(
                        "ModelConfigurationError: providers[{index}].providers: a cascade member cannot itself be a cascade"
                    ));
                }
                let unset = provider.get("timeout").is_none_or(Value::is_null);
                provider_from_config(provider, request_timeout_seconds.filter(|_| unset))
                    .map(|model| Arc::new(model) as Arc<dyn ModelBackend>)
            })
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(Arc::new(ModelCascade { providers }));
    }
    Ok(Arc::new(provider_from_config(
        config,
        request_timeout_seconds,
    )?))
}

pub(crate) fn provider_from_config(
    config: &Value,
    timeout_override: Option<f64>,
) -> Result<ProviderModel, String> {
    // Every member of anything else reads as unset, which would be the default model of the default provider.
    if !config.is_object() {
        return Err("ModelConfigurationError: a model configuration must be an object".into());
    }
    let (model, name) = (
        optional_string(config, "model")?,
        optional_string(config, "name")?,
    );
    let model = model.or(name).unwrap_or("gpt-4o-mini").to_string();
    let max_output_tokens = match config.get("max_output_tokens") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let Some(limit) = value.as_u64() else {
                return Err(
                    "ModelConfigurationError: max_output_tokens must be a positive 32-bit integer"
                        .into(),
                );
            };
            let Ok(limit) = u32::try_from(limit) else {
                return Err(
                    "ModelConfigurationError: max_output_tokens must be a positive 32-bit integer"
                        .into(),
                );
            };
            if limit == 0 {
                return Err(
                    "ModelConfigurationError: max_output_tokens must be a positive 32-bit integer"
                        .into(),
                );
            }
            Some(limit)
        }
    };
    let configured_url = optional_string(config, "base_url")?;
    let provider =
        resolve_provider(optional_string(config, "provider")?, &model, configured_url)?.to_string();
    let (base_url, api_key) = resolve_endpoint(
        &provider,
        configured_url,
        optional_string(config, "api_key")?,
    );

    // No temperature is sent unless the caller sets one.
    let temperature = optional_temperature(config)?;
    // No total request deadline unless the caller sets one.
    let timeout = match timeout_override {
        Some(seconds) if seconds.is_finite() && seconds > 0.0 => Some(seconds),
        Some(_) => {
            return Err("ModelConfigurationError: timeout must be a positive finite number".into())
        }
        None => optional_timeout(config)?,
    };
    let retries =
        optional_retry_attempts(config)?.unwrap_or(crate::transport::DEFAULT_RETRY_ATTEMPTS);
    let reasoning_effort = optional_string(config, "reasoning_effort")?.map(str::to_owned);
    if let Some(effort) = reasoning_effort.as_deref() {
        crate::effort::validate(&provider, effort)?;
    }
    let show_reasoning = match config.get("reasoning_display") {
        None | Some(Value::Null) => true,
        Some(value) => match value.as_str() {
            Some("summarized") => true,
            Some("omitted") => false,
            _ => return Err(
                "ModelConfigurationError: reasoning_display must be \"summarized\" or \"omitted\""
                    .into(),
            ),
        },
    };
    let cost_rate_provenance = optional(
        config,
        "cost_rate_provenance",
        "an object with the strings source and revision and the number expires_at_unix",
        |value| serde_json::from_value::<CostRateProvenance>(value.clone()).ok(),
    )?;

    // Anthropic's cache breakpoints are on by default for Anthropic and unset elsewhere.
    let prompt_caching =
        optional_bool(config, "anthropic_prompt_caching")?.unwrap_or(provider == "anthropic");
    // Refused here, where the configuration is read, and not at the first request of the model.
    if let Some(error) = config
        .get("extra")
        .and_then(|extra| crate::extra::members_error(&provider, extra, config.get("extra_body")))
    {
        return Err(error);
    }
    let mut backend = ProviderModel::new(provider, model, base_url, api_key, temperature)
        .with_reasoning_effort(reasoning_effort)
        .with_preserve_thinking(optional_bool(config, "preserve_thinking")?.unwrap_or(false))
        .with_reasoning_summaries(show_reasoning)
        .with_images(optional_bool(config, "images")?)
        .with_context_window_tokens(context_window_tokens(config)?)
        .with_store(optional_bool(config, "store")?.unwrap_or(false))
        .with_max_output_tokens(max_output_tokens)
        .with_gateway_options(
            config.get("extra_headers").filter(|value| !value.is_null()),
            config.get("extra_body").filter(|value| !value.is_null()),
            optional_bool(config, "stream_options_include_usage")?,
        )
        .with_extra_members(config.get("extra"))
        .with_anthropic_prompt_caching(prompt_caching)
        .with_retry_attempts(retries)
        .with_transport_options(crate::transport::TransportOptions::from_config(config)?)
        .with_cost_rates(
            optional_number(config, "prompt_cost_per_million_tokens")?,
            optional_number(config, "completion_cost_per_million_tokens")?,
        )
        .with_cache_cost_rates(
            optional_number(config, "cached_prompt_cost_per_million_tokens")?,
            optional_number(config, "cache_write_cost_per_million_tokens")?,
        )
        .with_cost_rate_provenance(cost_rate_provenance);
    if let Some(seconds) = timeout {
        backend = backend.with_timeout_seconds(seconds);
    }
    Ok(backend)
}

/// The `context_window_tokens` of a model configuration: absent, or a window with room for a reply.
fn context_window_tokens(config: &Value) -> Result<Option<u64>, String> {
    let window = optional(
        config,
        "context_window_tokens",
        "a non-negative integer",
        Value::as_u64,
    )?;
    let least = crate::reply_limit::MIN_CONTEXT_WINDOW;
    match window {
        Some(window) if window < least => Err(format!(
            "ModelConfigurationError: context_window_tokens must be at least {least}: a smaller window leaves no \
             room for a reply"
        )),
        _ => Ok(window),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_wrong_cascade_or_configuration_is_refused_and_names_no_default_model() {
        let entry = "providers[0] must be an object";
        for (config, says) in [
            (json!({"providers": ["anthropic:claude-sonnet"]}), entry),
            (json!({"providers": [123]}), entry),
            (json!({"providers": [null]}), entry),
            (
                json!({"providers": [{"providers": ["x"]}]}),
                "providers[0].providers: a cascade member cannot itself be a cascade",
            ),
            (json!({"providers": "bad"}), "providers must be an array"),
            (json!({"providers": []}), "providers must not be empty"),
            (
                json!({"providers": [{"name": "m"}], "temperature": 1}),
                "temperature is not read beside providers: set it on each member",
            ),
            (json!("bad"), "a model configuration must be an object"),
            (json!(123), "a model configuration must be an object"),
            (json!(null), "a model configuration must be an object"),
            (json!(["x"]), "a model configuration must be an object"),
        ] {
            let error = super::model_backend_from_config(&config, None)
                .err()
                .unwrap_or_else(|| panic!("{config} was taken"));
            assert!(error.ends_with(says), "{config}: {error}");
        }
    }

    use super::{
        api_key_env_names, base_url_env_names, default_base_url, infer_provider,
        missing_api_key_error, provider_from_config,
    };
    use serde_json::json;

    #[test]
    fn a_window_with_no_room_for_a_reply_is_refused() {
        let configured = |window: u64| {
            let config = json!({"model": "m", "context_window_tokens": window});
            provider_from_config(&config, None).map(drop)
        };
        for window in 0..4 {
            assert_eq!(
                configured(window).unwrap_err(),
                "ModelConfigurationError: context_window_tokens must be at least 4: a smaller window leaves no \
                 room for a reply"
            );
        }
        configured(4).unwrap();
    }

    #[test]
    fn a_member_of_the_wrong_type_is_refused_and_its_value_is_not_repeated() {
        let number = [
            "prompt_cost_per_million_tokens",
            "completion_cost_per_million_tokens",
            "cached_prompt_cost_per_million_tokens",
            "cache_write_cost_per_million_tokens",
        ];
        let boolean = [
            "anthropic_prompt_caching",
            "preserve_thinking",
            "images",
            "store",
            "stream_options_include_usage",
        ];
        let string = [
            "model",
            "name",
            "provider",
            "base_url",
            "api_key",
            "reasoning_effort",
        ];
        let cases = number
            .map(|field| (field, json!("sk-3"), "a number"))
            .into_iter()
            .chain(boolean.map(|field| (field, json!("sk-3"), "true or false")))
            .chain(string.map(|field| (field, json!(["sk-3"]), "a string")))
            .chain([
                ("context_window_tokens", json!("sk-3"), "integer"),
                (
                    "cost_rate_provenance",
                    json!({"source":"sk-3"}),
                    "an object",
                ),
                ("providers", json!("sk-3"), "an array"),
            ]);
        for (field, value, expected) in cases {
            let mut config = json!({});
            config[field] = value;
            let error = super::model_backend_from_config(&config, None)
                .err()
                .unwrap_or_else(|| panic!("{field} was accepted"));
            assert!(error.contains(field), "{error}");
            assert!(error.contains(expected), "{error}");
            assert!(!error.contains("sk-3"), "{error}");
            // Null is the same as unset.
            config[field] = json!(null);
            assert!(
                super::model_backend_from_config(&config, None).is_ok(),
                "{field}"
            );
        }
    }

    #[test]
    fn an_unset_endpoint_and_key_come_from_the_provider_variables() {
        let env = std::collections::HashMap::from([
            ("OPENAI_BASE_URL", "http://env-host/v1/"),
            ("OPENAI_API_KEY", "env-key"),
            ("ANTHROPIC_API_KEY", "anthropic-key"),
        ]);
        let lookup = |name: &str| env.get(name).map(|value| value.to_string());
        let resolve =
            |provider, url, key| super::resolve_endpoint_with(provider, url, key, &lookup);
        assert_eq!(
            resolve("openai", None, None),
            ("http://env-host/v1".to_string(), "env-key".to_string())
        );
        // What the request gives wins; an empty key counts as unset.
        assert_eq!(
            resolve("openai", Some("http://x/v1"), Some("k")),
            ("http://x/v1".to_string(), "k".to_string())
        );
        assert_eq!(resolve("openai", None, Some("")).1, "env-key");
        // Each provider reads its own variables and falls back to its own endpoint.
        assert_eq!(
            resolve("anthropic", None, None),
            (
                "https://api.anthropic.com/v1".to_string(),
                "anthropic-key".to_string()
            )
        );
        assert_eq!(resolve("gemini", None, None).1, "");
    }

    #[test]
    fn infers_provider_and_responses_endpoint_from_shared_model_config() {
        assert_eq!(infer_provider("claude-3-7-sonnet", None), "anthropic");
        assert_eq!(infer_provider("gemini-2.5-pro", None), "gemini");
        assert_eq!(
            infer_provider("gpt-4.1", Some("https://api.openai.com/v1/responses")),
            "openai_responses"
        );
        assert_eq!(infer_provider("gpt-4.1", None), "openai_chat");
        assert_eq!(
            super::resolve_provider(None, "claude-sonnet", None).unwrap(),
            "anthropic"
        );
        assert_eq!(
            super::resolve_provider(Some("openai_chat"), "claude-sonnet", None).unwrap(),
            "openai_chat"
        );
        assert!(super::resolve_provider(Some("other"), "model", None).is_err());
    }

    #[test]
    fn a_model_string_is_a_provider_prefix_and_a_name_or_a_bare_name() {
        use super::parse_model_string;
        assert_eq!(
            parse_model_string("openai:gpt-4o", None).unwrap(),
            ("openai_chat", "gpt-4o")
        );
        assert_eq!(
            parse_model_string("openai:gpt-4o", Some("https://x/v1/responses")).unwrap(),
            ("openai_responses", "gpt-4o")
        );
        assert_eq!(
            parse_model_string("anthropic:claude-sonnet", None).unwrap(),
            ("anthropic", "claude-sonnet")
        );
        assert_eq!(
            parse_model_string("gemini:gemini-2.5-pro", None).unwrap().0,
            "gemini"
        );
        assert_eq!(
            parse_model_string("claude-3-7-sonnet", None).unwrap(),
            ("anthropic", "claude-3-7-sonnet")
        );
        // A colon after something that is not a provider belongs to the name.
        assert_eq!(
            parse_model_string("llama3:8b", None).unwrap(),
            ("openai_chat", "llama3:8b")
        );
        assert!(parse_model_string("anthropic:", None).is_err());
        assert!(parse_model_string(" ", None).is_err());
    }

    #[test]
    fn output_token_limits_are_validated_by_rust_for_provider_configs() {
        for invalid in [
            json!(-1),
            json!(0),
            json!(1.5),
            json!(1.0),
            json!(u32::MAX as u64 + 1),
            json!(true),
            json!("12"),
        ] {
            let config = json!({"model":"gpt-4.1", "max_output_tokens":invalid});
            let error = provider_from_config(&config, None)
                .err()
                .expect("invalid limit rejected");
            assert!(error.contains("max_output_tokens"), "{error}");
        }
        let config = json!({"model":"gpt-4.1", "max_output_tokens":1});
        assert!(provider_from_config(&config, None).is_ok());
    }

    #[test]
    fn fractional_retry_attempts_are_rejected_and_integer_limits_are_normalized() {
        for invalid in [json!(1.5), json!(1.0)] {
            let config = json!({"model":"gpt-4.1", "retry_attempts":invalid});
            let error = provider_from_config(&config, None)
                .err()
                .expect("fractional retry count rejected");
            assert_eq!(
                error,
                "ModelConfigurationError: retry_attempts must be an integer"
            );
        }

        let negative = json!({"model":"gpt-4.1", "retry_attempts":-1});
        assert_eq!(
            provider_from_config(&negative, None).err().as_deref(),
            Some("ModelConfigurationError: retry_attempts must not be negative")
        );
        let text = json!({"model":"gpt-4.1", "retry_attempts":"3"});
        assert_eq!(
            provider_from_config(&text, None).err().as_deref(),
            Some("ModelConfigurationError: retry_attempts must be an integer")
        );

        let clamped = json!({"model":"gpt-4.1", "retry_attempts":11});
        assert!(provider_from_config(&clamped, None).is_ok());
    }

    #[test]
    fn a_model_given_no_base_url_reads_the_providers_endpoint_variables() {
        assert_eq!(
            base_url_env_names("openai_chat"),
            ["OPENAI_BASE_URL", "AZURE_AI_ENDPOINT"]
        );
        assert_eq!(base_url_env_names("anthropic"), ["ANTHROPIC_BASE_URL"]);
        assert_eq!(base_url_env_names("gemini"), ["GEMINI_BASE_URL"]);
    }

    #[test]
    fn the_credentials_of_every_configured_model_are_found() {
        let found = super::secrets_in(&json!({
            "model": {"provider": "openai_chat", "name": "m", "api_key": "main-key-0001"},
            "fallbacks": [{"provider": "anthropic", "name": "n", "api_key": "second-key-02",
                "extra_headers": {"x-gateway-token": "gateway-token-3"}}],
            "subagents": [{"agent": {"model": {"name": "m", "api_key": "main-key-0001",
                "base_url": "https://ann:pass-word-4@gateway.example/v1"}}}],
            "instructions": "no secret",
        }));
        for secret in [
            "main-key-0001",
            "second-key-02",
            "gateway-token-3",
            "pass-word-4",
        ] {
            let times = found.iter().filter(|known| *known == secret).count();
            assert_eq!(times, 1, "{secret}");
        }
        assert!(!found.iter().any(|known| known == "no secret"));
        assert!(super::secrets_in(&json!({"tools": [{"name": "a"}]})).is_empty());
    }

    #[test]
    fn only_the_providers_own_endpoint_needs_an_api_key() {
        let gemini = default_base_url("gemini");
        let error = missing_api_key_error("gemini", gemini, "").unwrap();
        assert!(error.contains("GEMINI_API_KEY"), "{error}");
        assert!(missing_api_key_error("gemini", &format!("{gemini}/"), "").is_some());
        assert!(missing_api_key_error("gemini", gemini, "key").is_none());
        assert!(missing_api_key_error("gemini", "http://127.0.0.1:9/v1", "").is_none());
        assert_eq!(
            api_key_env_names("openai_chat"),
            ["OPENAI_API_KEY", "AZURE_AI_KEY"]
        );
    }

    #[test]
    fn a_request_timeout_that_is_not_a_positive_number_is_refused() {
        let config = json!({"model":"gpt-4.1", "api_key":"k", "timeout":30});
        for seconds in [-1.0, 0.0, f64::NAN, f64::INFINITY] {
            let error = super::model_backend_from_config(&config, Some(seconds))
                .err()
                .unwrap_or_else(|| panic!("{seconds} was accepted"));
            assert_eq!(
                error,
                "ModelConfigurationError: timeout must be a positive finite number"
            );
        }
        assert!(super::model_backend_from_config(&config, Some(0.5)).is_ok());
    }

    #[test]
    fn a_temperature_or_timeout_of_the_wrong_kind_is_refused() {
        for (field, value, error) in [
            (
                "temperature",
                json!("0.2"),
                "ModelConfigurationError: temperature must be a finite number",
            ),
            (
                "timeout",
                json!(-5),
                "ModelConfigurationError: timeout must be a positive finite number",
            ),
            (
                "timeout",
                json!(0),
                "ModelConfigurationError: timeout must be a positive finite number",
            ),
            (
                "timeout",
                json!("30"),
                "ModelConfigurationError: timeout must be a positive finite number",
            ),
        ] {
            let mut config = json!({"model":"gpt-4.1"});
            config[field] = value;
            assert_eq!(
                provider_from_config(&config, None).err().as_deref(),
                Some(error),
                "{field}"
            );
        }
        let config = json!({"model":"gpt-4.1", "temperature":0.2, "timeout":30});
        assert!(provider_from_config(&config, None).is_ok());
    }
}
