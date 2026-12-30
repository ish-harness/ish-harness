use super::{handles::UniversalHandleRegistry, next_handle};
use crate::events::EventBus;
use serde_json::{json, Value};

/// The stored payload text of one event: `payload_text` verbatim, or the compact JSON of
/// `payload` (null when absent). The two are mutually exclusive.
fn event_payload_text(event: &Value) -> Result<String, String> {
    Ok(super::json_or_text_field(event, "payload")?.unwrap_or_else(|| "null".into()))
}

/// A subscription id of `events.poll` / `events.unsubscribe` must belong to the bus named by the
/// optional `handle` (the bus handle a handle-scoped facade sends).
fn check_subscription_bus(
    args: &Value,
    reg: &UniversalHandleRegistry,
    subscription: &str,
) -> Result<(), String> {
    let handle = match args.get("handle") {
        None | Some(Value::Null) => return Ok(()),
        Some(handle) => handle
            .as_str()
            .ok_or_else(|| crate::ffi::invalid_argument("Invalid event bus handle"))?,
    };
    match reg.event_subscriptions.get(subscription) {
        Some(entry) if entry.0 != handle => {
            Err("event subscription does not belong to this event bus handle".into())
        }
        _ => Ok(()),
    }
}

pub(super) fn dispatch(
    op: &str,
    args: &Value,
    reg: &UniversalHandleRegistry,
) -> Option<Result<Value, String>> {
    if !matches!(
        op,
        "events.create"
            | "events.publish"
            | "events.publish_batch"
            | "events.subscribe"
            | "events.poll"
            | "events.history"
            | "events.clear_history"
            | "events.inbox"
            | "events.unsubscribe"
            | "events.matches_topic"
            | "events.record_failure"
            | "events.failures"
            | "events.clear_failures"
            | "events.agent_tools"
            | "events.tool_action"
            | "events.callback.register"
            | "events.callback.unregister"
            | "events.callback.plan"
            | "events.callback.failure"
    ) {
        return None;
    }

    Some((|| match op {
        "events.create" => {
            let grammar = super::overrides::choice_any_case(args, "grammar", &["fnmatch", "mqtt"])?
                .unwrap_or_default();
            let id = next_handle("events");
            let capacity = match args.get("diagnostic_capacity") {
                None | Some(Value::Null) => 128,
                Some(value) => value
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(|| {
                        crate::ffi::invalid_argument(
                            "diagnostic_capacity must be a positive integer",
                        )
                    })?,
            };
            if capacity == 0 {
                return Err(crate::ffi::invalid_argument(
                    "diagnostic_capacity must be at least 1",
                ));
            }
            // Unset keeps Rust's default buffer of 1024 messages per subscription.
            let mut bus = EventBus::with_grammar(grammar.parse().unwrap_or_default());
            if let Some(buffer) = super::overrides::positive_usize(args, "subscription_buffer")? {
                bus = bus.with_subscription_buffer(buffer);
            }
            let subscription_buffer = bus.subscription_buffer();
            reg.event_buses.insert(id.clone(), bus);
            reg.event_failures.insert(
                id.clone(),
                std::sync::Arc::new(parking_lot::Mutex::new(
                    super::handles::EventFailureBuffer {
                        capacity,
                        rows: std::collections::VecDeque::new(),
                    },
                )),
            );
            let grammar_name = match reg.event_buses.get(&id).map(|bus| bus.grammar()) {
                Some(crate::events::TopicGrammar::Mqtt) => "mqtt",
                _ => "fnmatch",
            };
            Ok(json!({
                "handle": id,
                "grammar": grammar_name,
                "diagnostic_capacity": capacity,
                "subscription_buffer": subscription_buffer
            }))
        }
        "events.agent_tools" => {
            let agent_name = args.get("agent_name").and_then(Value::as_str);
            let mut tools = vec![
                json!({"name":"publish_event","description":"Publish a message to an event topic.","parameters":{"type":"object","properties":{"topic":{"type":"string"},"message":{"type":"string"}},"required":["topic","message"]}}),
                json!({"name":"send_message","description":"Send a direct message to another agent.","parameters":{"type":"object","properties":{"recipient":{"type":"string"},"message":{"type":"string"}},"required":["recipient","message"]}}),
            ];
            if agent_name.is_some_and(|name| !name.is_empty()) {
                tools.push(json!({"name":"check_inbox","description":"Check for unread messages addressed to this agent.","parameters":{"type":"object","properties":{}}}));
            }
            // With a bus handle every tool is operation-backed: Rust runs events.tool_action on that bus
            // (the model's arguments in `arguments`), so hosts bind the tools without a callback of their own.
            if let Some(handle) = args.get("handle").and_then(Value::as_str) {
                if !reg.event_buses.contains_key(handle) {
                    return Err(crate::ffi::invalid_argument("Invalid event bus handle"));
                }
                for tool in &mut tools {
                    let name = tool["name"].clone();
                    let object = tool.as_object_mut().expect("tool descriptors are objects");
                    object.insert("operation".into(), json!("events.tool_action"));
                    object.insert("arguments_field".into(), json!("arguments"));
                    object.insert("result_text_field".into(), json!("text"));
                    object.insert(
                        "base_payload".into(),
                        json!({"handle": handle, "name": name, "agent_name": agent_name}),
                    );
                }
            }
            Ok(json!({"tools": tools}))
        }
        "events.tool_action" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let name = args.get("name").and_then(Value::as_str).unwrap_or("");
            let input = args
                .get("arguments")
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or_else(|| json!({}));
            {
                use super::request_walk::{readable, Kind};
                readable(
                    &input,
                    "arguments",
                    &[
                        ("topic", Kind::Text),
                        ("message", Kind::Text),
                        ("recipient", Kind::Text),
                    ],
                )?;
            }
            let agent = args
                .get("agent_name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("agent");
            let bus = reg
                .event_buses
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid event bus handle"))?;
            match name {
                "publish_event" => {
                    let topic = input.get("topic").and_then(Value::as_str).unwrap_or("");
                    let message = input.get("message").and_then(Value::as_str).unwrap_or("");
                    let (event, _) = bus
                        .publish_event(topic, agent, &json!(message).to_string())
                        .map_err(|e| e.to_string())?;
                    Ok(json!({"text":format!("Published to {topic}"), "event":event}))
                }
                "send_message" => {
                    let recipient = input.get("recipient").and_then(Value::as_str).unwrap_or("");
                    let message = input.get("message").and_then(Value::as_str).unwrap_or("");
                    let (event, _) = bus
                        .publish_event(
                            &format!("inbox.{recipient}"),
                            agent,
                            &json!(message).to_string(),
                        )
                        .map_err(|e| e.to_string())?;
                    Ok(json!({"text":format!("Message sent to {recipient}"), "event":event}))
                }
                "check_inbox" => {
                    let recipient = args.get("agent_name").and_then(Value::as_str).unwrap_or("");
                    let events = bus.poll_inbox(recipient, true);
                    let lines = events
                        .iter()
                        .map(|event| {
                            let displayed = serde_json::from_str::<Value>(&event.payload)
                                .map(|v| event_display(&v))
                                .unwrap_or_else(|_| event.payload.clone());
                            format!("From {}: {displayed}", event.source)
                        })
                        .collect::<Vec<_>>();
                    Ok(
                        json!({"text":if lines.is_empty() {"No unread messages.".to_string()} else {lines.join("\n")}}),
                    )
                }
                _ => Err(crate::ffi::invalid_argument(format!(
                    "Unknown EventBus tool '{name}'"
                ))),
            }
        }
        "events.callback.register" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let callback_id = args
                .get("callback_id")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    crate::ffi::invalid_argument("events.callback.register requires callback_id")
                })?;
            let registration_id = next_handle("eventcb");
            let pattern = args
                .get("pattern")
                .and_then(Value::as_str)
                .unwrap_or(crate::events::DEFAULT_EVENT_SUBSCRIPTION_PATTERN);
            let handler_label = args
                .get("handler_label")
                .and_then(Value::as_str)
                .filter(|label| !label.is_empty())
                .unwrap_or("handler");
            let bus = reg
                .event_buses
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid event bus handle"))?;
            bus.register_callback(
                registration_id.clone(),
                callback_id.to_string(),
                pattern.to_string(),
                handler_label.to_string(),
            )?;
            Ok(json!({"registration_id": registration_id}))
        }
        "events.callback.unregister" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let registration_id = args
                .get("registration_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let bus = reg
                .event_buses
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid event bus handle"))?;
            Ok(json!({"unregistered": bus.unregister_callback(registration_id)}))
        }
        "events.callback.plan" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let topic = args.get("topic").and_then(Value::as_str).unwrap_or("");
            let bus = reg
                .event_buses
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid event bus handle"))?;
            let callbacks = bus
                .plan_callbacks(topic)
                .into_iter()
                .map(|(callback_id, handler_label)| {
                    json!({"callback_id": callback_id, "handler_label": handler_label})
                })
                .collect::<Vec<_>>();
            Ok(json!({"callbacks": callbacks}))
        }
        "events.callback.failure" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let event_id = args
                .get("event_id")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    crate::ffi::invalid_argument("events.callback.failure requires event_id")
                })?;
            let topic = args.get("topic").and_then(Value::as_str).ok_or_else(|| {
                crate::ffi::invalid_argument("events.callback.failure requires topic")
            })?;
            let handler_label = args
                .get("handler_label")
                .and_then(Value::as_str)
                .filter(|label| !label.is_empty())
                .ok_or_else(|| {
                    crate::ffi::invalid_argument("events.callback.failure requires handler_label")
                })?;
            record_failure(
                reg,
                handle,
                json!({"event_id": event_id, "topic": topic, "handler": handler_label}),
            )?;
            Ok(json!({"recorded": true}))
        }
        "events.record_failure" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let failure = args
                .get("failure")
                .cloned()
                .filter(Value::is_object)
                .ok_or_else(|| {
                    crate::ffi::invalid_argument("events.record_failure requires a failure object")
                })?;
            record_failure(reg, handle, failure)?;
            Ok(json!({"recorded": true}))
        }
        "events.failures" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let buffer = reg
                .event_failures
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid event bus handle"))?
                .clone();
            let rows = buffer.lock().rows.iter().cloned().collect::<Vec<_>>();
            Ok(json!({"failures": rows}))
        }
        "events.clear_failures" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let buffer = reg
                .event_failures
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid event bus handle"))?
                .clone();
            buffer.lock().rows.clear();
            Ok(json!({"cleared": true}))
        }
        "events.publish" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let bus = reg
                .event_buses
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid event bus handle"))?;
            let topic = args.get("topic").and_then(Value::as_str).unwrap_or("");
            let payload = event_payload_text(args)?;
            let source = args
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or(crate::events::DEFAULT_EVENT_SOURCE);
            let (event, delivered) = bus
                .publish_event(topic, source, &payload)
                .map_err(|e| e.to_string())?;
            Ok(json!({"delivered": delivered, "event": event}))
        }
        "events.publish_batch" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let bus = reg
                .event_buses
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid event bus handle"))?;
            let events = args
                .get("events")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let owned = events
                .iter()
                .map(|e| {
                    Ok((
                        e.get("topic")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        event_payload_text(e)?,
                    ))
                })
                .collect::<Result<Vec<_>, String>>()?;
            let refs = owned
                .iter()
                .map(|(topic, payload)| (topic.as_str(), payload.as_str()))
                .collect::<Vec<_>>();
            let source = args
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or(crate::events::DEFAULT_EVENT_SOURCE);
            let (published, delivered) = bus
                .publish_batch_with_source(&refs, source)
                .map_err(|e| e.to_string())?;
            Ok(json!({"delivered": delivered, "events": published}))
        }
        "events.subscribe" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let bus = reg
                .event_buses
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid event bus handle"))?;
            // The pattern is required (the caller says what it listens to); a non-string is refused.
            let pattern = args.get("pattern").and_then(Value::as_str).ok_or_else(|| {
                super::invalid_argument("events.subscribe requires a string pattern")
            })?;
            let (receiver, subscriber_id) = bus.subscribe_with_id(pattern);
            let subscription = next_handle("sub");
            reg.event_subscriptions.insert(
                subscription.clone(),
                (
                    handle.to_string(),
                    subscriber_id,
                    std::sync::Arc::new(parking_lot::Mutex::new(receiver)),
                ),
            );
            Ok(json!({"subscription": subscription}))
        }
        "events.poll" => {
            let subscription = args
                .get("subscription")
                .and_then(Value::as_str)
                .unwrap_or("");
            check_subscription_bus(args, reg, subscription)?;
            let receiver = reg
                .event_subscriptions
                .get(subscription)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid event subscription"))?
                .2
                .clone();
            let limit = match args.get("limit") {
                None | Some(Value::Null) => crate::events::DEFAULT_EVENT_POLL_LIMIT,
                Some(value) => value
                    .as_u64()
                    .and_then(|number| usize::try_from(number).ok())
                    .ok_or_else(|| {
                        crate::ffi::invalid_argument("limit must be a non-negative integer")
                    })?,
            }
            .clamp(1, 1000);
            // `wait_ms` lets a host block in Rust until an event arrives (or the wait
            // elapses) instead of running its own poll/sleep loop.
            let wait = std::time::Duration::from_millis(
                super::overrides::nonnegative_u64(args, "wait_ms")?
                    .unwrap_or(0)
                    .min(60_000),
            );
            // The call's own cancellation token (the host's Cancellation, passed to the completion entry point)
            // ends the wait with `stream_cancelled`.
            let call_token = super::call_cancellation();
            let cancelled = || call_token.as_ref().is_some_and(|t| t.is_cancelled());
            if cancelled() {
                return Err(super::completion::CANCELLED.into());
            }
            let deadline = std::time::Instant::now() + wait;
            let mut messages = Vec::new();
            let mut lagged = 0_u64;
            let mut closed = false;
            loop {
                // Locked for one try only: another poll of this subscription must not wait out
                // this one, past its own `wait_ms` and cancellation.
                {
                    let mut receiver = receiver.lock();
                    for _ in 0..limit {
                        match receiver.try_recv() {
                            Ok(payload) => messages.push(payload),
                            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(n)) => {
                                lagged += n
                            }
                            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
                            // Unsubscribed, or the bus is closed: nothing more can arrive.
                            Err(tokio::sync::broadcast::error::TryRecvError::Closed) => {
                                closed = true;
                                break;
                            }
                        }
                    }
                }
                if closed && messages.is_empty() && lagged == 0 {
                    return Err(crate::ffi::invalid_argument("Invalid event subscription"));
                }
                if closed || !messages.is_empty() || std::time::Instant::now() >= deadline {
                    break;
                }
                if cancelled() {
                    return Err(super::completion::CANCELLED.into());
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Ok(json!({"messages": messages, "lagged": lagged}))
        }
        "events.history" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let bus = reg
                .event_buses
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid event bus handle"))?;
            Ok(json!({"events": bus.history()}))
        }
        "events.clear_history" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let bus = reg
                .event_buses
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid event bus handle"))?;
            bus.clear_history();
            Ok(json!({"cleared": true}))
        }
        "events.inbox" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let bus = reg
                .event_buses
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid event bus handle"))?;
            let agent = args.get("agent").and_then(Value::as_str).unwrap_or("");
            let events =
                if let Some(timestamp) = args.get("since_timestamp").and_then(Value::as_f64) {
                    bus.inbox_since(agent, timestamp)
                } else {
                    bus.poll_inbox(
                        agent,
                        args.get("unread_only")
                            .and_then(Value::as_bool)
                            .unwrap_or(crate::events::DEFAULT_INBOX_UNREAD_ONLY),
                    )
                };
            Ok(json!({"events": events}))
        }
        "events.unsubscribe" => {
            let subscription = args
                .get("subscription")
                .and_then(Value::as_str)
                .unwrap_or("");
            check_subscription_bus(args, reg, subscription)?;
            let removed = reg.event_subscriptions.remove(subscription);
            super::uses::forget(subscription);
            let unsubscribed = if let Some((_, (bus_handle, subscriber_id, _))) = removed {
                reg.event_buses
                    .get(&bus_handle)
                    .map(|bus| bus.unsubscribe(subscriber_id))
                    .unwrap_or(false)
            } else {
                false
            };
            Ok(json!({"unsubscribed": unsubscribed}))
        }
        "events.matches_topic" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let bus = reg
                .event_buses
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid event bus handle"))?;
            let topic = args.get("topic").and_then(Value::as_str).unwrap_or("");
            let pattern = args
                .get("pattern")
                .and_then(Value::as_str)
                .unwrap_or(crate::events::DEFAULT_EVENT_SUBSCRIPTION_PATTERN);
            Ok(json!({"matches": crate::events::topic_matches(topic, pattern, bus.grammar())}))
        }
        _ => unreachable!("operation name was checked above"),
    })())
}

fn record_failure(
    reg: &UniversalHandleRegistry,
    handle: &str,
    mut failure: Value,
) -> Result<(), String> {
    let buffer = reg
        .event_failures
        .get(handle)
        .ok_or_else(|| crate::ffi::invalid_argument("Invalid event bus handle"))?
        .clone();
    let fields = failure
        .as_object_mut()
        .ok_or_else(|| crate::ffi::invalid_type("Event delivery failure must be an object"))?;
    if ["event_id", "topic", "handler"]
        .iter()
        .all(|key| fields.contains_key(*key))
    {
        fields
            .entry("error_type")
            .or_insert_with(|| Value::String("CallbackError".to_string()));
        fields.entry("timestamp").or_insert_with(|| {
            Value::from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs_f64(),
            )
        });
    }
    let mut buffer = buffer.lock();
    buffer.rows.push_back(failure);
    while buffer.rows.len() > buffer.capacity {
        buffer.rows.pop_front();
    }
    Ok(())
}

fn event_display(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(v) => {
            if *v {
                "True".into()
            } else {
                "False".into()
            }
        }
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(event_display)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(items) => format!(
            "{{{}}}",
            items
                .iter()
                .map(|(k, v)| format!("'{}': {}", k, event_display(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        _ => value.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::dispatch;
    use crate::ffi::handles::UniversalHandleRegistry;
    use serde_json::json;

    fn dispatch_ok(
        op: &str,
        args: serde_json::Value,
        registry: &UniversalHandleRegistry,
    ) -> serde_json::Value {
        dispatch(op, &args, registry)
            .expect("events operation should be handled")
            .expect("events operation should succeed")
    }

    /// A poll that waits ends as its subscription is removed, since nothing can arrive any more.
    #[test]
    fn a_waiting_poll_ends_when_its_subscription_is_removed() {
        for remove in ["events.unsubscribe", "handle.close"] {
            let registry = std::sync::Arc::new(UniversalHandleRegistry::default());
            let created = dispatch_ok("events.create", json!({}), &registry);
            let bus = created["handle"].as_str().expect("bus handle").to_string();
            let subscribed = dispatch_ok(
                "events.subscribe",
                json!({"handle": bus, "pattern": "t"}),
                &registry,
            );
            let subscription = subscribed["subscription"].clone();
            let receiver = registry
                .event_subscriptions
                .get(subscription.as_str().expect("subscription"))
                .map(|entry| std::sync::Arc::downgrade(&entry.2))
                .expect("the subscription");
            let (done, answer) = std::sync::mpsc::channel();
            let (shared, polled) = (registry.clone(), subscription.clone());
            std::thread::spawn(move || {
                let request = json!({"subscription": polled, "wait_ms": 60_000});
                let _ = done.send(dispatch("events.poll", &request, &shared));
            });
            // The poll holds the receiver once it has found the subscription: from then on it
            // waits on it, and only the removal can end it.
            let started = std::time::Instant::now();
            while receiver.strong_count() < 2 {
                assert!(started.elapsed().as_secs() < 20, "the poll never began");
                std::thread::yield_now();
            }
            match remove {
                "events.unsubscribe" => {
                    dispatch_ok(
                        remove,
                        json!({"handle": bus, "subscription": subscription}),
                        &registry,
                    );
                }
                _ => {
                    crate::ffi::handles::close_handle_now(&registry, &bus).expect("handle.close");
                }
            }
            let out = answer
                .recv_timeout(std::time::Duration::from_secs(20))
                .expect("the poll waited on");
            assert!(out.is_some_and(|out| out.is_err()), "{remove}");
        }
    }

    #[test]
    fn publish_payload_text_is_stored_verbatim() {
        let registry = UniversalHandleRegistry::default();
        let created = dispatch_ok("events.create", json!({}), &registry);
        let bus = created["handle"].as_str().expect("bus handle");
        let published = dispatch_ok(
            "events.publish",
            json!({"handle": bus, "topic": "t", "payload_text": "not  json {"}),
            &registry,
        );
        assert_eq!(published["event"]["payload"], "not  json {");
        let batch = dispatch_ok(
            "events.publish_batch",
            json!({"handle": bus, "events": [
                {"topic": "t", "payload_text": "{\"a\":  1}"},
                {"topic": "t", "payload": {"a": 1}},
            ]}),
            &registry,
        );
        assert_eq!(batch["events"][0]["payload"], "{\"a\":  1}");
        assert_eq!(batch["events"][1]["payload"], "{\"a\":1}");
        let both = dispatch(
            "events.publish",
            &json!({"handle": bus, "topic": "t", "payload": 1, "payload_text": "x"}),
            &registry,
        )
        .unwrap();
        assert!(both.unwrap_err().contains("mutually exclusive"));
    }

    #[test]
    fn event_bus_dispatch_supports_publish_batch_poll_history_and_closeout() {
        let registry = UniversalHandleRegistry::default();
        let created = dispatch_ok("events.create", json!({}), &registry);
        let bus = created["handle"].as_str().expect("bus handle");

        let subscribed = dispatch_ok(
            "events.subscribe",
            json!({"handle": bus, "pattern": "task.*"}),
            &registry,
        );
        let subscription = subscribed["subscription"].as_str().expect("subscription");

        let published = dispatch_ok(
            "events.publish",
            json!({"handle": bus, "topic": "task.done", "payload": {"ok": true}}),
            &registry,
        );
        assert_eq!(published["delivered"], 1);
        let polled = dispatch_ok(
            "events.poll",
            json!({"subscription": subscription}),
            &registry,
        );
        assert_eq!(polled["messages"].as_array().unwrap().len(), 1);
        assert_eq!(polled["lagged"], 0);

        let batch = dispatch_ok(
            "events.publish_batch",
            json!({
                "handle": bus,
                "source": "worker",
                "events": [
                    {"topic": "task.started", "payload": {"id": 1}},
                    {"topic": "task.failed", "payload": {"id": 2}}
                ]
            }),
            &registry,
        );
        assert_eq!(batch["events"].as_array().unwrap().len(), 2);

        let history = dispatch_ok("events.history", json!({"handle": bus}), &registry);
        assert_eq!(history["events"].as_array().unwrap().len(), 3);
        assert_eq!(
            dispatch_ok("events.clear_history", json!({"handle": bus}), &registry)["cleared"],
            true
        );
        assert!(
            dispatch_ok("events.history", json!({"handle": bus}), &registry)["events"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        assert_eq!(
            dispatch_ok(
                "events.unsubscribe",
                json!({"subscription": subscription}),
                &registry
            )["unsubscribed"],
            true
        );
        assert_eq!(
            dispatch_ok(
                "events.unsubscribe",
                json!({"subscription": subscription}),
                &registry
            )["unsubscribed"],
            false
        );
        assert!(dispatch("events.unknown", &json!({}), &registry).is_none());
    }

    /// A bus handle that is not text must not skip the check of the subscription's bus.
    #[test]
    fn a_bus_handle_that_is_not_text_reads_no_subscription() {
        let registry = UniversalHandleRegistry::default();
        let bus = dispatch_ok("events.create", json!({}), &registry)["handle"].clone();
        let subscribe = json!({"handle": bus, "pattern": "*"});
        let subscription =
            dispatch_ok("events.subscribe", subscribe, &registry)["subscription"].clone();
        for op in ["events.poll", "events.unsubscribe"] {
            let args = json!({"handle": 5, "subscription": subscription});
            let refused = dispatch(op, &args, &registry).unwrap();
            assert_eq!(
                refused.unwrap_err(),
                crate::ffi::invalid_argument("Invalid event bus handle"),
                "{op}"
            );
        }
        let args = json!({"handle": null, "subscription": subscription});
        assert_eq!(
            dispatch_ok("events.unsubscribe", args, &registry)["unsubscribed"],
            true
        );
    }

    #[test]
    fn a_waiting_poll_ends_with_stream_cancelled_when_its_token_fires() {
        let registry = UniversalHandleRegistry::default();
        let bus = dispatch_ok("events.create", json!({}), &registry)["handle"].clone();
        let subscription = dispatch_ok(
            "events.subscribe",
            json!({"handle": bus, "pattern": "*"}),
            &registry,
        )["subscription"]
            .clone();
        let token = crate::ffi::c_api::ish_ffi_cancellation_token_create();
        let call_token = crate::ffi::c_api::token_by_id(token)
            .unwrap()
            .run_cancellation()
            .token;
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            crate::ffi::c_api::ish_ffi_cancellation_token_cancel_id(token);
        });
        let started = std::time::Instant::now();
        let error = crate::ffi::with_call_cancellation(Some(call_token.clone()), || {
            dispatch(
                "events.poll",
                &json!({"subscription": subscription, "wait_ms": 10_000}),
                &registry,
            )
        })
        .unwrap()
        .unwrap_err();
        canceller.join().unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(
            crate::ffi::agent_run_error_envelope(error)["code"],
            "stream_cancelled"
        );
        // Already cancelled: no wait at all.
        let error = crate::ffi::with_call_cancellation(Some(call_token), || {
            dispatch(
                "events.poll",
                &json!({"subscription": subscription}),
                &registry,
            )
        })
        .unwrap()
        .unwrap_err();
        assert_eq!(error, "operation cancelled");
        crate::ffi::c_api::ish_ffi_cancellation_token_release(token);
    }

    #[test]
    fn poll_and_unsubscribe_accept_the_owning_bus_handle_only() {
        let registry = UniversalHandleRegistry::default();
        let bus = dispatch_ok("events.create", json!({}), &registry)["handle"].clone();
        let other = dispatch_ok("events.create", json!({}), &registry)["handle"].clone();
        let subscription = dispatch_ok(
            "events.subscribe",
            json!({"handle": bus, "pattern": "*"}),
            &registry,
        )["subscription"]
            .clone();
        dispatch_ok(
            "events.publish",
            json!({"handle": bus, "topic": "t", "payload": 1}),
            &registry,
        );
        for op in ["events.poll", "events.unsubscribe"] {
            let refused = dispatch(
                op,
                &json!({"handle": other, "subscription": subscription}),
                &registry,
            )
            .unwrap()
            .unwrap_err();
            assert_eq!(
                refused,
                "event subscription does not belong to this event bus handle"
            );
        }
        let polled = dispatch_ok(
            "events.poll",
            json!({"handle": bus, "subscription": subscription}),
            &registry,
        );
        assert_eq!(polled["messages"].as_array().unwrap().len(), 1);
        let gone = dispatch_ok(
            "events.unsubscribe",
            json!({"handle": bus, "subscription": subscription}),
            &registry,
        );
        assert_eq!(gone["unsubscribed"], true);
    }

    #[test]
    fn topic_match_operation_uses_the_bus_grammar() {
        let registry = UniversalHandleRegistry::default();
        let fnmatch = dispatch_ok("events.create", json!({"grammar":"fnmatch"}), &registry)
            ["handle"]
            .as_str()
            .unwrap()
            .to_string();
        let mqtt = dispatch_ok("events.create", json!({"grammar":"mqtt"}), &registry)["handle"]
            .as_str()
            .unwrap()
            .to_string();

        assert_eq!(
            dispatch_ok(
                "events.matches_topic",
                json!({"handle":fnmatch,"topic":"callbacks.ok","pattern":"callbacks.*"}),
                &registry
            )["matches"],
            true
        );
        assert_eq!(
            dispatch_ok(
                "events.matches_topic",
                json!({"handle":mqtt,"topic":"sensor.temp.high","pattern":"sensor.+.high"}),
                &registry
            )["matches"],
            true
        );
        assert_eq!(
            dispatch_ok(
                "events.matches_topic",
                json!({"handle":mqtt,"topic":"sensor.temp.high","pattern":"sensor.#"}),
                &registry
            )["matches"],
            true
        );
        assert_eq!(
            dispatch_ok(
                "events.matches_topic",
                json!({"handle":mqtt,"topic":"sensor.temp.high","pattern":"sensor.+"}),
                &registry
            )["matches"],
            false
        );
    }

    #[test]
    fn event_delivery_failures_use_a_bounded_rust_fifo() {
        let registry = UniversalHandleRegistry::default();
        let handle = dispatch_ok(
            "events.create",
            json!({"diagnostic_capacity": 2}),
            &registry,
        )["handle"]
            .as_str()
            .unwrap()
            .to_string();
        for n in 0..3 {
            dispatch_ok(
                "events.record_failure",
                json!({"handle":handle,"failure":{"sequence":n}}),
                &registry,
            );
        }
        let rows = dispatch_ok("events.failures", json!({"handle":handle}), &registry);
        assert_eq!(rows["failures"], json!([{"sequence":1},{"sequence":2}]));
        dispatch_ok("events.clear_failures", json!({"handle":handle}), &registry);
        assert_eq!(
            dispatch_ok("events.failures", json!({"handle":handle}), &registry)["failures"],
            json!([])
        );
    }

    #[test]
    fn event_callback_failure_defaults_are_rust_owned() {
        let registry = UniversalHandleRegistry::default();
        let handle = dispatch_ok("events.create", json!({}), &registry)["handle"]
            .as_str()
            .unwrap()
            .to_string();
        dispatch_ok(
            "events.record_failure",
            json!({"handle":handle,"failure":{"event_id":"e1","topic":"t","handler":"h"}}),
            &registry,
        );
        let failure =
            &dispatch_ok("events.failures", json!({"handle":handle}), &registry)["failures"][0];
        assert_eq!(failure["error_type"], "CallbackError");
        assert!(failure["timestamp"].as_f64().unwrap_or_default() > 0.0);
    }

    #[test]
    fn callback_plan_uses_rust_order_matching_deduplication_and_unregister() {
        let registry = UniversalHandleRegistry::default();
        let handle = dispatch_ok("events.create", json!({"grammar":"mqtt"}), &registry)["handle"]
            .as_str()
            .unwrap()
            .to_string();
        let first = dispatch_ok(
            "events.callback.register",
            json!({"handle":handle,"callback_id":"handler-a","handler_label":"worker","pattern":"jobs.+"}),
            &registry,
        )["registration_id"]
            .as_str()
            .unwrap()
            .to_string();
        dispatch_ok(
            "events.callback.register",
            json!({"handle":handle,"callback_id":"handler-a","handler_label":"worker","pattern":"jobs.done"}),
            &registry,
        );
        dispatch_ok(
            "events.callback.register",
            json!({"handle":handle,"callback_id":"handler-b","handler_label":"audit","pattern":"jobs.#"}),
            &registry,
        );
        dispatch_ok(
            "events.callback.register",
            json!({"handle":handle,"callback_id":"handler-c","pattern":"jobs.done"}),
            &registry,
        );

        let plan = dispatch_ok(
            "events.callback.plan",
            json!({"handle":handle,"topic":"jobs.done"}),
            &registry,
        );
        assert_eq!(
            plan["callbacks"],
            json!([
                {"callback_id":"handler-a","handler_label":"worker"},
                {"callback_id":"handler-b","handler_label":"audit"},
                {"callback_id":"handler-c","handler_label":"handler"}
            ])
        );
        let unmatched = dispatch_ok(
            "events.callback.plan",
            json!({"handle":handle,"topic":"other.done"}),
            &registry,
        );
        assert_eq!(unmatched["callbacks"], json!([]));

        assert_eq!(
            dispatch_ok(
                "events.callback.unregister",
                json!({"handle":handle,"registration_id":first}),
                &registry,
            )["unregistered"],
            true
        );
        let after_unregister = dispatch_ok(
            "events.callback.plan",
            json!({"handle":handle,"topic":"jobs.done"}),
            &registry,
        );
        assert_eq!(
            after_unregister["callbacks"],
            json!([
                {"callback_id":"handler-a","handler_label":"worker"},
                {"callback_id":"handler-b","handler_label":"audit"},
                {"callback_id":"handler-c","handler_label":"handler"}
            ])
        );
    }

    #[test]
    fn callback_failure_operation_builds_canonical_bounded_record() {
        let registry = UniversalHandleRegistry::default();
        let handle = dispatch_ok("events.create", json!({"diagnostic_capacity":1}), &registry)
            ["handle"]
            .as_str()
            .unwrap()
            .to_string();
        for (event_id, topic, label) in [
            ("event-1", "jobs.failed", "worker"),
            ("event-2", "jobs.retry", "reviewer"),
        ] {
            dispatch_ok(
                "events.callback.failure",
                json!({"handle":handle,"event_id":event_id,"topic":topic,"handler_label":label}),
                &registry,
            );
        }
        let rows = dispatch_ok("events.failures", json!({"handle":handle}), &registry);
        assert_eq!(rows["failures"].as_array().unwrap().len(), 1);
        let failure = &rows["failures"][0];
        assert_eq!(failure["event_id"], "event-2");
        assert_eq!(failure["topic"], "jobs.retry");
        assert_eq!(failure["handler"], "reviewer");
        assert_eq!(failure["error_type"], "CallbackError");
        assert!(failure["timestamp"].as_f64().unwrap_or_default() > 0.0);
    }

    #[test]
    fn event_poll_rejects_invalid_limits_and_preserves_default_and_zero_clamp() {
        let registry = UniversalHandleRegistry::default();
        let created = dispatch_ok("events.create", json!({}), &registry);
        let bus = created["handle"].as_str().expect("bus handle");
        let subscribed = dispatch_ok(
            "events.subscribe",
            json!({"handle": bus, "pattern": "task.*"}),
            &registry,
        );
        let subscription = subscribed["subscription"].as_str().expect("subscription");

        // A supplied zero is clamped to one, preserving the existing poll behavior.
        for id in 1..=2 {
            dispatch_ok(
                "events.publish",
                json!({"handle": bus, "topic": "task.done", "payload": {"id": id}}),
                &registry,
            );
        }
        let zero = dispatch_ok(
            "events.poll",
            json!({"subscription": subscription, "limit": 0}),
            &registry,
        );
        assert_eq!(zero["messages"].as_array().unwrap().len(), 1);

        // Omitted limits still use the established default.
        let defaulted = dispatch_ok(
            "events.poll",
            json!({"subscription": subscription}),
            &registry,
        );
        assert_eq!(defaulted["messages"].as_array().unwrap().len(), 1);

        for invalid in [json!(-1), json!(1.5), json!("10")] {
            let error = dispatch(
                "events.poll",
                &json!({"subscription": subscription, "limit": invalid}),
                &registry,
            )
            .expect("events operation should be handled")
            .expect_err("invalid poll limit should be rejected");
            assert_eq!(
                error,
                crate::ffi::invalid_argument("limit must be a non-negative integer")
            );
        }
    }

    #[test]
    fn a_waiting_poll_does_not_hold_up_another_poll_of_its_subscription() {
        let registry = std::sync::Arc::new(UniversalHandleRegistry::default());
        let bus = dispatch_ok("events.create", json!({}), &registry)["handle"].clone();
        let subscription = dispatch_ok(
            "events.subscribe",
            json!({"handle": bus, "pattern": "task.*"}),
            &registry,
        )["subscription"]
            .clone();
        let waiting = {
            let (registry, subscription) = (registry.clone(), subscription.clone());
            std::thread::spawn(move || {
                dispatch_ok(
                    "events.poll",
                    json!({"subscription": subscription, "wait_ms": 20_000}),
                    &registry,
                )
            })
        };
        // until the first poll is inside its wait
        std::thread::sleep(std::time::Duration::from_millis(200));
        let started = std::time::Instant::now();
        let immediate = dispatch_ok(
            "events.poll",
            json!({"subscription": subscription, "wait_ms": 0}),
            &registry,
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert_eq!(immediate["messages"], json!([]));
        dispatch_ok(
            "events.publish",
            json!({"handle": bus, "topic": "task.done", "payload": 1}),
            &registry,
        );
        let waited = waiting.join().unwrap();
        assert_eq!(waited["messages"].as_array().unwrap().len(), 1);
    }
}
