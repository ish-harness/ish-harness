use super::{CostRateRequirement, ModelBackend, ModelError};
use crate::call::{AttemptUsage, ModelCallOptions, ModelEvent, ModelReply, ResolvedLimits};
use crate::types::{ChatMessage, MessagePart, ModelResponse};
use crate::wire::{WireMessage, WirePart};
use async_trait::async_trait;

/// Ordered provider fallback. Each provider retains its own transport settings and retries.
pub struct ModelCascade {
    pub providers: Vec<std::sync::Arc<dyn ModelBackend>>,
}

/// Adds the variables of a member that has no API key; any other failure clears `missing`.
fn note_missing_credential(missing: &mut Option<Vec<String>>, error: &ModelError) {
    match (error.cause(), missing.as_mut()) {
        (ModelError::MissingCredential { variables, .. }, Some(known)) => {
            for name in variables {
                if !known.contains(name) {
                    known.push(name.clone());
                }
            }
        }
        _ => *missing = None,
    }
}

/// The failure of a cascade whose members all failed: a missing credential when no member had one.
fn all_failed(failures: &[String], missing: Option<Vec<String>>) -> ModelError {
    let message = format!(
        "All model cascade providers failed: {}",
        failures.join("; ")
    );
    match missing {
        Some(variables) => ModelError::MissingCredential { message, variables },
        None => ModelError::Other(message),
    }
}

/// The error of a cascade that stops at member `index`: the window and length errors the loop
/// acts on pass through as they are, any other terminal error is named with its provider.
/// The usage of attempts that members before it were billed for is carried along.
fn stopped_at(index: usize, error: ModelError, billed: Vec<AttemptUsage>) -> ModelError {
    let (error, own) = error.into_parts();
    let error = match error {
        ModelError::ContextOverflow(_)
        | ModelError::LengthError(_)
        | ModelError::RoomTooSmall { .. } => error,
        error => ModelError::Other(format!(
            "Model cascade stopped at provider {}: {error}",
            index + 1
        )),
    };
    error.after_billed_attempts(billed.into_iter().chain(own).collect())
}

/// A member's reply, with the attempts members before it were billed for placed first.
fn with_billed(mut reply: ModelReply, mut billed: Vec<AttemptUsage>) -> ModelReply {
    billed.append(&mut reply.failed_attempts);
    reply.failed_attempts = billed;
    reply
}

/// The member (its index) a reasoning part came from, in its `provider_data`.
const MEMBER: &str = "member";

/// Reasoning is sent back unmasked, because its provider refuses it changed. That provider has
/// seen it; another member gets none that holds a secret.
fn for_member(data: Option<&serde_json::Value>, index: usize) -> bool {
    let Some(data) = data.filter(|data| data[crate::wire::HOLDS_SECRET] == true) else {
        return true;
    };
    data[MEMBER]
        .as_u64()
        .is_none_or(|from| from == index as u64)
}

/// `reply` with its reasoning marked as the member's.
fn from_member(mut reply: ModelReply, index: usize) -> ModelReply {
    for part in &mut reply.reasoning {
        let data = part
            .provider_data
            .get_or_insert_with(|| serde_json::json!({}));
        if let Some(data) = data.as_object_mut() {
            data.insert(MEMBER.into(), index.into());
        }
    }
    reply
}

/// Attempt numbers across the members: falling over to the next member is a new attempt, so a
/// member's attempts are numbered after those of the members before it, and the switch is
/// announced with a `Retry` event. Every consumer then drops a failed member's streamed text
/// as it drops a failed attempt's.
#[derive(Default)]
struct Attempts {
    /// Added to the attempt numbers of the member being called.
    offset: u32,
    /// The highest attempt number given out so far.
    last: u32,
}

impl Attempts {
    fn forward(&mut self, event: ModelEvent, on_event: &mut (dyn FnMut(ModelEvent) + Send)) {
        let event = match event {
            ModelEvent::Text { attempt, text } => ModelEvent::Text {
                attempt: attempt + self.offset,
                text,
            },
            ModelEvent::Reasoning { attempt, text } => ModelEvent::Reasoning {
                attempt: attempt + self.offset,
                text,
            },
            ModelEvent::Retry {
                attempt,
                reason,
                status,
                delay_ms,
                usage,
            } => ModelEvent::Retry {
                attempt: attempt + self.offset,
                reason,
                status,
                delay_ms,
                usage: usage.map(|usage| self.shift(usage)),
            },
            warning @ ModelEvent::Warning(_) => warning,
        };
        if let ModelEvent::Text { attempt, .. }
        | ModelEvent::Reasoning { attempt, .. }
        | ModelEvent::Retry { attempt, .. } = &event
        {
            self.last = self.last.max(*attempt);
        }
        on_event(event);
    }

    /// The member at `index` failed with `error` and the next one is called.
    fn fall_over(
        &mut self,
        index: usize,
        error: &ModelError,
        on_event: &mut (dyn FnMut(ModelEvent) + Send),
    ) {
        // The member's earlier attempts were announced with its own `Retry` events. `error` is
        // numbered among the cascade's attempts already.
        let usage = error
            .failed_attempts()
            .last()
            .cloned()
            .filter(|usage| usage.attempt == self.last);
        self.offset = self.last + 1;
        self.last = self.offset;
        let status = match error.cause() {
            ModelError::ProviderResponse { status, .. } => *status,
            _ => None,
        };
        on_event(ModelEvent::Retry {
            attempt: self.offset,
            reason: format!("provider {} failed: {error}", index + 1),
            status,
            delay_ms: 0,
            usage,
        });
    }

    fn shift_usage(&self, attempts: Vec<AttemptUsage>) -> Vec<AttemptUsage> {
        attempts
            .into_iter()
            .map(|usage| self.shift(usage))
            .collect()
    }

    fn shift(&self, mut usage: AttemptUsage) -> AttemptUsage {
        usage.attempt += self.offset;
        usage
    }

    fn shift_reply(&self, mut reply: ModelReply) -> ModelReply {
        reply.attempt += self.offset;
        reply.failed_attempts = self.shift_usage(std::mem::take(&mut reply.failed_attempts));
        reply
    }

    fn shift_error(&self, error: ModelError) -> ModelError {
        let (error, attempts) = error.into_parts();
        error.after_billed_attempts(self.shift_usage(attempts))
    }
}

impl ModelCascade {
    /// The largest reply limit any member configures: the limit the loop plans with, which no
    /// member's own limit may be exceeded by.
    fn largest_reply_limit(&self) -> Option<u32> {
        self.providers
            .iter()
            .filter_map(|provider| provider.resolved_limits().reply_limit)
            .max()
    }

    /// The options one member is called with. A reply limit the loop left at the cascade's
    /// largest is replaced by the member's own configured limit; a narrower one (the loop's
    /// room in the window) still caps the member.
    fn options_for(
        &self,
        provider: &std::sync::Arc<dyn ModelBackend>,
        options: &ModelCallOptions,
    ) -> ModelCallOptions {
        let mut member = options.clone();
        member.reply_limit = match (options.reply_limit, self.largest_reply_limit()) {
            (Some(limit), Some(largest)) if limit == largest => None,
            (Some(limit), _) => Some(
                provider
                    .resolved_limits()
                    .reply_limit
                    .map_or(limit, |own| own.min(limit)),
            ),
            (None, _) => None,
        };
        member
    }
}

#[async_trait]
impl ModelBackend for ModelCascade {
    fn refused_configuration(&self) -> Option<String> {
        self.providers
            .iter()
            .find_map(|provider| provider.refused_configuration())
    }

    fn unsendable_configuration(&self) -> Option<String> {
        let refusals: Option<Vec<String>> = self
            .providers
            .iter()
            .map(|provider| provider.unsendable_configuration())
            .collect();
        refusals?.into_iter().next()
    }

    fn cost_rate_requirements(&self) -> Vec<CostRateRequirement> {
        if self.providers.is_empty() {
            return vec![CostRateRequirement::AgentFallback];
        }
        self.providers
            .iter()
            .flat_map(|provider| provider.cost_rate_requirements())
            .collect()
    }

    fn resolved_limits(&self) -> ResolvedLimits {
        let mut limits = self
            .providers
            .first()
            .map(|provider| provider.resolved_limits())
            .unwrap_or_default();
        limits.reply_limit = self.largest_reply_limit();
        // Kept for whichever provider takes them; the others get a note on the wire.
        limits.images = self
            .providers
            .iter()
            .any(|provider| provider.resolved_limits().images);
        // A summary call may be answered by any of them: the plan reserves the largest budget.
        limits.summary_thinking_budget = self
            .providers
            .iter()
            .map(|provider| provider.resolved_limits().summary_thinking_budget)
            .max()
            .unwrap_or(0);
        limits
    }

    fn settings(&self) -> Vec<crate::settings::ModelSettings> {
        self.providers
            .iter()
            .flat_map(|provider| provider.settings())
            .collect()
    }

    async fn call(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
        schema: Option<&serde_json::Value>,
        options: &ModelCallOptions,
        on_event: &mut (dyn FnMut(ModelEvent) + Send),
    ) -> Result<ModelReply, ModelError> {
        if self.providers.is_empty() {
            return Err(ModelError::Configuration(
                "Model cascade requires at least one provider".into(),
            ));
        }
        let mut failures = Vec::new();
        let mut missing = Some(Vec::new());
        let mut billed = Vec::new();
        let mut attempts = Attempts::default();
        let last = self.providers.len() - 1;
        for (index, provider) in self.providers.iter().enumerate() {
            let mut history = std::borrow::Cow::Borrowed(history);
            let foreign = |part: &MessagePart| matches!(part, MessagePart::Reasoning { provider_data, .. } if !for_member(provider_data.as_ref(), index));
            if history.iter().any(|m| m.content.iter().any(foreign)) {
                for message in history.to_mut() {
                    message.content.retain(|part| !foreign(part));
                }
            }
            let result = provider
                .call(
                    &history,
                    tools,
                    schema,
                    &self.options_for(provider, options),
                    &mut |event| attempts.forward(event, on_event),
                )
                .await;
            match result {
                Ok(reply) => {
                    let reply = from_member(attempts.shift_reply(reply), index);
                    return Ok(with_billed(reply, billed));
                }
                Err(error) if !error.is_terminal_for_cascade() => {
                    // numbered as this member's attempts, before the switch
                    let error = attempts.shift_error(error);
                    failures.push(format!("provider {}: {error}", index + 1));
                    note_missing_credential(&mut missing, &error);
                    if index < last {
                        attempts.fall_over(index, &error, on_event);
                    }
                    billed.extend(error.into_parts().1);
                }
                Err(error) => return Err(stopped_at(index, attempts.shift_error(error), billed)),
            }
        }
        Err(all_failed(&failures, missing).after_billed_attempts(billed))
    }

    async fn call_messages(
        &self,
        messages: &[WireMessage],
        tools: &[serde_json::Value],
        schema: Option<&serde_json::Value>,
        options: &ModelCallOptions,
        on_event: &mut (dyn FnMut(ModelEvent) + Send),
    ) -> Result<ModelReply, ModelError> {
        if self.providers.is_empty() {
            return Err(ModelError::Configuration(
                "Model cascade requires at least one provider".into(),
            ));
        }
        let mut failures = Vec::new();
        let mut missing = Some(Vec::new());
        let mut billed = Vec::new();
        let mut attempts = Attempts::default();
        let last = self.providers.len() - 1;
        for (index, provider) in self.providers.iter().enumerate() {
            let mut messages = std::borrow::Cow::Borrowed(messages);
            let foreign = |part: &WirePart| matches!(part, WirePart::Reasoning(part) if !for_member(part.provider_data.as_ref(), index));
            if messages.iter().any(|m| m.parts.iter().any(foreign)) {
                for message in messages.to_mut() {
                    message.parts.retain(|part| !foreign(part));
                }
            }
            let result = provider
                .call_messages(
                    &messages,
                    tools,
                    schema,
                    &self.options_for(provider, options),
                    &mut |event| attempts.forward(event, on_event),
                )
                .await;
            match result {
                Ok(reply) => {
                    let reply = from_member(attempts.shift_reply(reply), index);
                    return Ok(with_billed(reply, billed));
                }
                Err(error) if !error.is_terminal_for_cascade() => {
                    // numbered as this member's attempts, before the switch
                    let error = attempts.shift_error(error);
                    failures.push(format!("provider {}: {error}", index + 1));
                    note_missing_credential(&mut missing, &error);
                    if index < last {
                        attempts.fall_over(index, &error, on_event);
                    }
                    billed.extend(error.into_parts().1);
                }
                Err(error) => return Err(stopped_at(index, attempts.shift_error(error), billed)),
            }
        }
        Err(all_failed(&failures, missing).after_billed_attempts(billed))
    }

    async fn generate(&self, history: &[ChatMessage]) -> Result<ModelResponse, String> {
        self.generate_with_tools(history, &[]).await
    }

    async fn generate_with_tools(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
    ) -> Result<ModelResponse, String> {
        self.generate_with_tools_and_schema(history, tools, None)
            .await
    }

    async fn generate_with_tools_and_schema(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
        schema: Option<&serde_json::Value>,
    ) -> Result<ModelResponse, String> {
        self.generate_with_tools_and_schema_model_error(history, tools, schema)
            .await
            .map_err(String::from)
    }

    async fn generate_with_tools_and_schema_model_error(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
        schema: Option<&serde_json::Value>,
    ) -> Result<ModelResponse, ModelError> {
        if self.providers.is_empty() {
            return Err(ModelError::Configuration(
                "Model cascade requires at least one provider".into(),
            ));
        }
        let mut failures = Vec::new();
        let mut missing = Some(Vec::new());
        let mut billed = Vec::new();
        for (index, provider) in self.providers.iter().enumerate() {
            match provider
                .generate_with_tools_and_schema_model_error(history, tools, schema)
                .await
            {
                Ok(mut response) => {
                    crate::call::add_billed_attempts(&mut response, &billed);
                    return Ok(response);
                }
                Err(error) if !error.is_terminal_for_cascade() => {
                    failures.push(format!("provider {}: {error}", index + 1));
                    note_missing_credential(&mut missing, &error);
                    billed.extend(error.into_parts().1);
                }
                Err(error) => return Err(stopped_at(index, error, billed)),
            }
        }
        Err(all_failed(&failures, missing).after_billed_attempts(billed))
    }

    async fn generate_stream_with_tools(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
        on_chunk: &mut (dyn FnMut(String) + Send),
    ) -> Result<ModelResponse, String> {
        self.generate_stream_with_tools_and_schema(history, tools, None, on_chunk)
            .await
    }

    async fn generate_stream_with_tools_and_schema(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
        schema: Option<&serde_json::Value>,
        on_chunk: &mut (dyn FnMut(String) + Send),
    ) -> Result<ModelResponse, String> {
        self.generate_stream_with_tools_and_schema_model_error(history, tools, schema, on_chunk)
            .await
            .map_err(String::from)
    }

    async fn generate_stream_with_tools_and_schema_model_error(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
        schema: Option<&serde_json::Value>,
        on_chunk: &mut (dyn FnMut(String) + Send),
    ) -> Result<ModelResponse, ModelError> {
        if self.providers.is_empty() {
            return Err(ModelError::Configuration(
                "Model cascade requires at least one provider".into(),
            ));
        }
        let mut failures = Vec::new();
        let mut missing = Some(Vec::new());
        let mut billed = Vec::new();
        for (index, provider) in self.providers.iter().enumerate() {
            // held back until the member succeeds, so a member can start a broken attempt again:
            // its text is dropped here
            let mut buffered = Vec::new();
            let result = provider
                .call(
                    history,
                    tools,
                    schema,
                    &ModelCallOptions::default(),
                    &mut |event| match event {
                        ModelEvent::Text { text, .. } => buffered.push(text),
                        ModelEvent::Retry { .. } => buffered.clear(),
                        _ => {}
                    },
                )
                .await
                .map(ModelReply::into_billed_response);
            match result {
                Ok(mut response) => {
                    for chunk in buffered {
                        on_chunk(chunk);
                    }
                    crate::call::add_billed_attempts(&mut response, &billed);
                    return Ok(response);
                }
                Err(error) if !error.is_terminal_for_cascade() => {
                    failures.push(format!("provider {}: {error}", index + 1));
                    note_missing_credential(&mut missing, &error);
                    billed.extend(error.into_parts().1);
                }
                Err(error) => return Err(stopped_at(index, error, billed)),
            }
        }
        Err(all_failed(&failures, missing).after_billed_attempts(billed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Notes the reasoning it is sent, answers with some of its own, or is overloaded.
    struct Thinker {
        name: &'static str,
        up: std::sync::atomic::AtomicBool,
        seen: Mutex<Vec<String>>,
    }

    impl Thinker {
        fn new(name: &'static str) -> Arc<Self> {
            Arc::new(Self {
                name,
                up: true.into(),
                seen: Mutex::default(),
            })
        }
    }

    #[async_trait]
    impl ModelBackend for Thinker {
        async fn generate(&self, _history: &[ChatMessage]) -> Result<ModelResponse, String> {
            unreachable!()
        }

        async fn call_messages(
            &self,
            messages: &[WireMessage],
            _tools: &[serde_json::Value],
            _schema: Option<&serde_json::Value>,
            _options: &ModelCallOptions,
            _on_event: &mut (dyn FnMut(ModelEvent) + Send),
        ) -> Result<ModelReply, ModelError> {
            let thoughts = messages.iter().flat_map(|m| m.reasoning());
            let seen: Vec<String> = thoughts.filter_map(|part| part.text.clone()).collect();
            self.seen.lock().unwrap().push(seen.join(","));
            if !self.up.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(ModelError::ProviderResponse {
                    status: Some(503),
                    message: "overloaded".into(),
                    retry_after_seconds: None,
                });
            }
            let response: ModelResponse = serde_json::from_value(serde_json::json!({
                "content": "ok", "tool_calls": [], "prompt_tokens": 1, "completion_tokens": 1,
                "total_tokens": 2, "latency_ms": 0.0, "provider": self.name, "model": "m",
                "estimated_cost_usd": null
            }))
            .unwrap();
            let mut reply = ModelReply::from_response(response);
            reply.reasoning = vec![crate::ReasoningPart {
                text: Some(format!("thought of {}", self.name)),
                ..Default::default()
            }];
            Ok(reply)
        }
    }

    #[tokio::test]
    async fn reasoning_with_a_secret_goes_back_to_the_member_it_came_from_and_to_no_other() {
        let (first, second) = (Thinker::new("first"), Thinker::new("second"));
        let cascade = ModelCascade {
            providers: vec![first.clone(), second.clone()],
        };
        let ask = |messages: Vec<WireMessage>| {
            let cascade = &cascade;
            async move {
                let options = ModelCallOptions::default();
                cascade
                    .call_messages(&messages, &[], None, &options, &mut |_| {})
                    .await
                    .unwrap()
            }
        };
        let reply = ask(vec![WireMessage::text("user", "go")]).await;
        for secret in [false, true] {
            // As the engine keeps the reply, and marks it where it finds a secret.
            let mut kept = ChatMessage::with_parts("assistant", reply.assistant_parts());
            if let (true, MessagePart::Reasoning { provider_data, .. }) =
                (secret, &mut kept.content[0])
            {
                provider_data.as_mut().unwrap()[crate::wire::HOLDS_SECRET] = true.into();
            }
            let messages = crate::wire::from_chat(&[kept]);
            let up = |up| first.up.store(up, std::sync::atomic::Ordering::SeqCst);
            up(true);
            ask(messages.clone()).await;
            up(false);
            ask(messages).await;
            let last = |of: &Thinker| of.seen.lock().unwrap().last().cloned();
            assert_eq!(last(&first).unwrap(), "thought of first");
            let other = if secret { "" } else { "thought of first" };
            assert_eq!(last(&second).unwrap(), other, "secret: {secret}");
        }
    }

    struct StubBackend {
        reply_limit: Option<u32>,
        result: Mutex<Option<Result<ModelReply, ModelError>>>,
        seen_limits: Arc<Mutex<Vec<Option<u32>>>>,
    }

    impl StubBackend {
        fn new(
            reply_limit: Option<u32>,
            result: Result<ModelReply, ModelError>,
            seen_limits: Arc<Mutex<Vec<Option<u32>>>>,
        ) -> Self {
            Self {
                reply_limit,
                result: Mutex::new(Some(result)),
                seen_limits,
            }
        }
    }

    #[async_trait]
    impl ModelBackend for StubBackend {
        fn resolved_limits(&self) -> ResolvedLimits {
            ResolvedLimits {
                reply_limit: self.reply_limit,
                ..ResolvedLimits::default()
            }
        }

        async fn generate(&self, _history: &[ChatMessage]) -> Result<ModelResponse, String> {
            unreachable!()
        }

        async fn call(
            &self,
            _history: &[ChatMessage],
            _tools: &[serde_json::Value],
            _schema: Option<&serde_json::Value>,
            options: &ModelCallOptions,
            _on_event: &mut (dyn FnMut(ModelEvent) + Send),
        ) -> Result<ModelReply, ModelError> {
            self.seen_limits.lock().unwrap().push(options.reply_limit);
            self.result
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| Err(ModelError::Other("exhausted".into())))
        }

        async fn call_messages(
            &self,
            _messages: &[WireMessage],
            _tools: &[serde_json::Value],
            _schema: Option<&serde_json::Value>,
            options: &ModelCallOptions,
            _on_event: &mut (dyn FnMut(ModelEvent) + Send),
        ) -> Result<ModelReply, ModelError> {
            self.seen_limits.lock().unwrap().push(options.reply_limit);
            self.result
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| Err(ModelError::Other("exhausted".into())))
        }

        async fn generate_with_tools_and_schema_model_error(
            &self,
            _history: &[ChatMessage],
            _tools: &[serde_json::Value],
            _schema: Option<&serde_json::Value>,
        ) -> Result<ModelResponse, ModelError> {
            self.seen_limits.lock().unwrap().push(None);
            self.result
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| Err(ModelError::Other("exhausted".into())))
                .map(|reply| reply.response)
        }

        async fn generate_stream_with_tools_and_schema_model_error(
            &self,
            history: &[ChatMessage],
            tools: &[serde_json::Value],
            schema: Option<&serde_json::Value>,
            _on_chunk: &mut (dyn FnMut(String) + Send),
        ) -> Result<ModelResponse, ModelError> {
            self.generate_with_tools_and_schema_model_error(history, tools, schema)
                .await
        }
    }

    fn ok_reply() -> ModelReply {
        ModelReply::from_response(ModelResponse {
            content: Some("ok".into()),
            tool_calls: Vec::new(),
            prompt_tokens: 1,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: 1,
            reasoning_tokens: 0,
            total_tokens: 2,
            latency_ms: 1.0,
            provider: None,
            model: None,
            estimated_cost_usd: None,
            cost_rate_provenance: None,
        })
    }

    #[tokio::test]
    async fn cascade_preserves_loop_errors_on_call_and_call_messages() {
        for err in [
            ModelError::ContextOverflow("too long".into()),
            ModelError::LengthError("max tokens too large".into()),
            ModelError::RoomTooSmall {
                room: 100,
                needed: 1_024,
            },
        ] {
            let first_seen = Arc::new(Mutex::new(Vec::new()));
            let second_seen = Arc::new(Mutex::new(Vec::new()));
            let cascade = ModelCascade {
                providers: vec![
                    Arc::new(StubBackend::new(
                        Some(8_192),
                        Err(err.clone()),
                        first_seen.clone(),
                    )),
                    Arc::new(StubBackend::new(
                        Some(8_192),
                        Ok(ok_reply()),
                        second_seen.clone(),
                    )),
                ],
            };
            let got = cascade
                .call(&[], &[], None, &ModelCallOptions::default(), &mut |_| {})
                .await
                .unwrap_err();
            assert_eq!(got, err);
            assert_eq!(second_seen.lock().unwrap().len(), 0);

            let first_seen_msg = Arc::new(Mutex::new(Vec::new()));
            let second_seen_msg = Arc::new(Mutex::new(Vec::new()));
            let cascade_msg = ModelCascade {
                providers: vec![
                    Arc::new(StubBackend::new(
                        Some(8_192),
                        Err(err.clone()),
                        first_seen_msg.clone(),
                    )),
                    Arc::new(StubBackend::new(
                        Some(8_192),
                        Ok(ok_reply()),
                        second_seen_msg.clone(),
                    )),
                ],
            };
            let got_msg = cascade_msg
                .call_messages(&[], &[], None, &ModelCallOptions::default(), &mut |_| {})
                .await
                .unwrap_err();
            assert_eq!(got_msg, err);
            assert_eq!(second_seen_msg.lock().unwrap().len(), 0);
        }
    }

    #[tokio::test]
    async fn cascade_preserves_loop_errors_on_the_generate_methods() {
        for err in [
            ModelError::ContextOverflow("too long".into()),
            ModelError::LengthError("max tokens too large".into()),
            ModelError::RoomTooSmall {
                room: 100,
                needed: 1_024,
            },
        ] {
            for streaming in [false, true] {
                let second_seen = Arc::new(Mutex::new(Vec::new()));
                let cascade = ModelCascade {
                    providers: vec![
                        Arc::new(StubBackend::new(
                            Some(8_192),
                            Err(err.clone()),
                            Arc::new(Mutex::new(Vec::new())),
                        )),
                        Arc::new(StubBackend::new(
                            Some(8_192),
                            Ok(ok_reply()),
                            second_seen.clone(),
                        )),
                    ],
                };
                let got = if streaming {
                    cascade
                        .generate_stream_with_tools_and_schema_model_error(
                            &[],
                            &[],
                            None,
                            &mut |_| {},
                        )
                        .await
                } else {
                    cascade
                        .generate_with_tools_and_schema_model_error(&[], &[], None)
                        .await
                }
                .unwrap_err();
                assert_eq!(got, err, "streaming: {streaming}");
                assert_eq!(second_seen.lock().unwrap().len(), 0);
            }
        }
    }

    #[tokio::test]
    async fn cascade_uses_member_reply_limit_when_loop_passes_largest() {
        let first_seen = Arc::new(Mutex::new(Vec::new()));
        let second_seen = Arc::new(Mutex::new(Vec::new()));
        let cascade = ModelCascade {
            providers: vec![
                Arc::new(StubBackend::new(
                    Some(16_384),
                    Err(ModelError::RequestTransport("timeout".into())),
                    first_seen.clone(),
                )),
                Arc::new(StubBackend::new(
                    Some(8_192),
                    Ok(ok_reply()),
                    second_seen.clone(),
                )),
            ],
        };
        assert_eq!(cascade.resolved_limits().reply_limit, Some(16_384));
        let options = ModelCallOptions {
            reply_limit: Some(16_384),
            ..ModelCallOptions::default()
        };
        cascade
            .call(&[], &[], None, &options, &mut |_| {})
            .await
            .unwrap();
        assert_eq!(*first_seen.lock().unwrap(), vec![None]);
        assert_eq!(*second_seen.lock().unwrap(), vec![None]);
    }

    #[tokio::test]
    async fn a_cascade_without_any_credential_is_a_missing_credential() {
        let missing = |name: &str| ModelError::MissingCredential {
            message: format!("set {name}"),
            variables: vec![name.into()],
        };
        let run = |second: ModelError| async move {
            let members = [missing("FIRST_KEY"), second].map(|error| {
                Arc::new(StubBackend::new(None, Err(error), Default::default()))
                    as Arc<dyn ModelBackend>
            });
            let cascade = ModelCascade {
                providers: members.into(),
            };
            cascade
                .call(&[], &[], None, &ModelCallOptions::default(), &mut |_| {})
                .await
                .unwrap_err()
        };
        match run(missing("SECOND_KEY")).await {
            ModelError::MissingCredential { variables, .. } => {
                assert_eq!(variables, ["FIRST_KEY", "SECOND_KEY"]);
            }
            other => panic!("{other:?}"),
        }
        let mixed = run(ModelError::RequestTransport("down".into())).await;
        assert!(matches!(mixed, ModelError::Other(_)), "{mixed:?}");
    }
}
