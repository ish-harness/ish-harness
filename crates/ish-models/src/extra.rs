//! The members a caller adds to the request body of a model (`extra` and `extra_body` of a model configuration):
//! what `extra` may not name, and where the values of both are, so that they are masked.

use serde_json::Value;

/// What Rust writes into the request body of `provider`, on every call or only on some: the fields `extra` does not
/// name, and the options it does not name of the objects that are written option by option. Gemini also reads a field
/// under its snake case name, which is the same field.
fn written_members(provider: &str) -> (&'static [&'static str], &'static [&'static str]) {
    match provider {
        "openai_chat" => (
            &[
                "model",
                "messages",
                "stream",
                "temperature",
                "max_tokens",
                "max_completion_tokens",
                "reasoning_effort",
                "tools",
                "parallel_tool_calls",
                "response_format",
            ],
            &[
                "stream_options.include_usage",
                "chat_template_kwargs.preserve_thinking",
            ],
        ),
        "openai_responses" => (
            &[
                "model",
                "input",
                "stream",
                "store",
                "include",
                "temperature",
                "reasoning",
                "max_output_tokens",
                "text",
                "tools",
                "parallel_tool_calls",
            ],
            &[],
        ),
        "anthropic" => (
            &[
                "model",
                "messages",
                "system",
                "max_tokens",
                "stream",
                "tools",
                "thinking",
                "output_config",
                "temperature",
            ],
            &[],
        ),
        "gemini" => (
            &[
                "contents",
                "systemInstruction",
                "system_instruction",
                "tools",
                "generation_config",
            ],
            &[
                "generationConfig.temperature",
                "generationConfig.maxOutputTokens",
                "generationConfig.max_output_tokens",
                "generationConfig.thinkingConfig",
                "generationConfig.thinking_config",
                "generationConfig.responseMimeType",
                "generationConfig.response_mime_type",
                "generationConfig.responseSchema",
                "generationConfig.response_schema",
            ],
        ),
        _ => (&[], &[]),
    }
}

/// The refusal of the `extra` of a model of `provider` whose `extra_body` is `extra_body`, if it is refused.
pub(crate) fn members_error(
    provider: &str,
    extra: &Value,
    extra_body: Option<&Value>,
) -> Option<String> {
    if extra.is_null() {
        return None;
    }
    let Some(members) = extra.as_object() else {
        return Some("ModelConfigurationError: extra must be a JSON object".to_string());
    };
    let (fields, options) = written_members(provider);
    let gateway = extra_body.and_then(Value::as_object);
    let written = |name: &str| {
        Some(format!(
            "ModelConfigurationError: extra cannot override provider request field '{name}'"
        ))
    };
    members.iter().find_map(|(key, value)| {
        if fields.contains(&key.as_str()) {
            return written(key);
        }
        let other = gateway.and_then(|gateway| gateway.get(key));
        let both = |name: &str| {
            Some(format!(
                "ModelConfigurationError: extra and extra_body both set '{name}'"
            ))
        };
        if !crate::MERGED_BODY_OBJECTS.contains(&key.as_str()) {
            return other.and_then(|_| both(key));
        }
        let Some(value) = value.as_object() else {
            return Some(format!(
                "ModelConfigurationError: extra.{key} must be a JSON object"
            ));
        };
        value.keys().find_map(|option| {
            let name = format!("{key}.{option}");
            if options.contains(&name.as_str()) {
                written(&name)
            } else if other.is_some_and(|other| other.get(option).is_some()) {
                both(&name)
            } else {
                None
            }
        })
    })
}

/// The refusal of the `extra_body` of a model of `provider`, if it is refused.
pub fn body_error(provider: &str, extra_body: &Value) -> Option<String> {
    let Some(object) = extra_body.as_object() else {
        return Some("ModelConfigurationError: extra_body must be a JSON object".into());
    };
    if object
        .get("stream_options")
        .is_some_and(|value| !value.is_object())
    {
        return Some(
            "ModelConfigurationError: extra_body.stream_options must be a JSON object".into(),
        );
    }
    let protected = crate::provider::protected_body_members(provider);
    if let Some(key) = object.keys().find(|key| protected.contains(&key.as_str())) {
        return Some(format!(
            "ModelConfigurationError: extra_body cannot override provider request field '{key}'"
        ));
    }
    (!matches!(provider, "openai_chat" | "openai_responses")).then(|| {
        "ModelConfigurationError: extra_body is supported only by OpenAI-compatible providers"
            .into()
    })
}

/// The refusal of the `extra` of a model configuration, or of a member of its cascade, by the provider each names.
/// `None` too when no provider is found: the configuration is refused for that where the model is made.
pub fn config_error(config: &Value) -> Option<String> {
    if let Some(members) = config.get("providers").and_then(Value::as_array) {
        return members.iter().find_map(config_error);
    }
    let extra = config.get("extra").filter(|extra| !extra.is_null())?;
    let text = |key: &str| config.get(key).and_then(Value::as_str);
    let model = text("model").or_else(|| text("name"));
    let provider = crate::config::resolve_provider(
        text("provider"),
        model.unwrap_or("gpt-4o-mini"),
        text("base_url"),
    )
    .ok()?;
    members_error(provider, extra, config.get("extra_body"))
}

/// The members of a definition whose value is a model configuration.
const MODEL_MEMBERS: [&str; 4] = [
    "model",
    "model_config",
    "speculative_draft_model",
    "providers",
];

/// Calls `each` with the `extra` and the `extra_body` of every model configuration in `value`: of `value` itself when
/// `is_model` says that it is one, and of those under its model members, at any depth.
pub fn each_body_member(value: &mut Value, is_model: bool, each: &mut dyn FnMut(&mut Value)) {
    match value {
        Value::Object(members) => {
            for (key, member) in members.iter_mut() {
                if is_model && (key == "extra" || key == "extra_body") {
                    each(member);
                } else {
                    each_body_member(member, MODEL_MEMBERS.contains(&key.as_str()), each);
                }
            }
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| each_body_member(item, is_model, each)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::{config_error, members_error};
    use crate::effort::Thinking;
    use crate::MERGED_BODY_OBJECTS as MERGED;
    use serde_json::{json, Value};

    const PROVIDERS: [&str; 4] = ["openai_chat", "openai_responses", "anthropic", "gemini"];

    /// A request body of `provider` with everything on that a configuration and a call can turn on.
    fn full_body(provider: &str, thinking: &Thinking) -> Value {
        let model = crate::provider::ProviderModel::new(
            provider.into(),
            "m".into(),
            "http://127.0.0.1:1".into(),
            "k".into(),
            Some(1.0),
        )
        .with_reasoning_effort(Some("low".into()))
        .with_preserve_thinking(provider == "openai_chat")
        .with_store(provider == "openai_responses")
        .with_anthropic_prompt_caching(provider == "anthropic");
        let tools = [json!({"type": "function", "function": {"name": "t", "parameters": {}}})];
        let schema = json!({"type": "object", "properties": {"a": {"type": "string"}}});
        let messages = crate::wire::from_chat(&[
            crate::types::ChatMessage::system("s"),
            crate::types::ChatMessage::user("u"),
        ]);
        model
            .request_body(&messages, &tools, Some(&schema), Some(64), thinking)
            .unwrap()
    }

    #[test]
    fn nothing_rust_writes_can_be_named_by_extra() {
        for provider in PROVIDERS {
            for thinking in [Thinking::Budget(2048), Thinking::Adaptive("low")] {
                let body = full_body(provider, &thinking);
                for (key, value) in body.as_object().unwrap() {
                    if !MERGED.contains(&key.as_str()) {
                        let error = members_error(provider, &json!({ key: 1 }), None);
                        assert!(
                            error.is_some(),
                            "{provider}: {key} is written and not refused"
                        );
                        continue;
                    }
                    for option in value.as_object().unwrap().keys() {
                        let extra = json!({key: {option: 1}});
                        let error = members_error(provider, &extra, None);
                        assert!(error.is_some(), "{provider}: {key}.{option} is not refused");
                    }
                }
            }
        }
    }

    /// What no body above carries: written only on some calls.
    #[test]
    fn what_rust_writes_on_some_calls_is_refused_too() {
        for (provider, extra) in [
            ("openai_chat", json!({"max_tokens": 9})),
            ("openai_chat", json!({"max_completion_tokens": 9})),
            (
                "openai_chat",
                json!({"stream_options": {"include_usage": false}}),
            ),
            (
                "openai_chat",
                json!({"chat_template_kwargs": {"preserve_thinking": false}}),
            ),
            ("openai_responses", json!({"include": []})),
            (
                "gemini",
                json!({"generationConfig": {"max_output_tokens": 9}}),
            ),
            ("gemini", json!({"generation_config": {}})),
        ] {
            assert!(
                members_error(provider, &extra, None).is_some(),
                "{provider}: {extra}"
            );
        }
    }

    #[test]
    fn what_rust_does_not_write_stays_allowed() {
        for (provider, extra) in [
            (
                "openai_chat",
                json!({"stream_options": {"x": 1}, "top_p": 0.5}),
            ),
            ("openai_responses", json!({"max_tokens": 9})),
            ("anthropic", json!({"top_k": 3})),
            (
                "gemini",
                json!({"generationConfig": {"topK": 3}, "temperature": 1}),
            ),
        ] {
            assert_eq!(
                members_error(provider, &extra, None),
                None,
                "{provider}: {extra}"
            );
        }
    }

    #[test]
    fn an_object_written_option_by_option_takes_an_object() {
        for key in MERGED {
            for provider in PROVIDERS {
                let error = members_error(provider, &json!({ *key: 1 }), None).unwrap();
                assert!(error.contains(key), "{error}");
            }
        }
    }

    #[test]
    fn each_cascade_member_is_judged_by_its_own_provider() {
        let member =
            |provider: &str| json!({"provider": provider, "name": "m", "extra": {"system": "s"}});
        assert_eq!(
            config_error(&json!({"providers": [member("openai_chat")]})),
            None
        );
        let cascade = json!({"providers": [member("openai_chat"), member("anthropic")]});
        assert!(config_error(&cascade).unwrap().contains("'system'"));
    }
}
