use super::{handles::UniversalHandleRegistry, next_handle};
use crate::events::EventBus;
use serde_json::{json, Value};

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
            let grammar = args
                .get("grammar")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let id = next_handle("events");
            let capacity = match args.get("diagnostic_capacity") {
                None | Some(Value::Null) => 128,
                Some(value) => value
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(|| "diagnostic_capacity must be a positive integer".to_string())?,
            };
            if capacity == 0 {
                return Err("diagnostic_capacity must be at least 1".into());
            }
            reg.event_buses.insert(
                id.clone(),
                EventBus::with_grammar(grammar.parse().unwrap_or_default()),
            );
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
            Ok(json!({"handle": id, "grammar": grammar_name}))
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
            Ok(json!({"tools": tools}))
        }
        "events.tool_action" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let name = args.get("name").and_then(Value::as_str).unwrap_or("");
            let input = args
                .get("arguments")
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| json!({}));
            let agent = args
                .get("agent_name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("agent");
            let bus = reg
                .event_buses
                .get(handle)
                .ok_or("Invalid event bus handle")?;
            match name {
                "publish_event" => {
                    let topic = input.get("topic").and_then(Value::as_str).unwrap_or("");
                    let message = input.get("message").and_then(Value::as_str).unwrap_or("");
                    let (event, _) = bus.publish_event(topic, agent, &json!(message).to_string());
                    Ok(json!({"text":format!("Published to {topic}"), "event":event}))
                }
                "send_message" => {
                    let recipient = input.get("recipient").and_then(Value::as_str).unwrap_or("");
                    let message = input.get("message").and_then(Value::as_str).unwrap_or("");
                    let (event, _) = bus.publish_event(
                        &format!("inbox.{recipient}"),
                        agent,
                        &json!(message).to_string(),
                    );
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
                _ => Err(format!("Unknown EventBus tool '{name}'")),
            }
        }
        "events.callback.register" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let callback_id = args
                .get("callback_id")
                .and_then(Value::as_str)
                .ok_or("events.callback.register requires callback_id")?;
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
                .ok_or("Invalid event bus handle")?;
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
                .ok_or("Invalid event bus handle")?;
            Ok(json!({"unregistered": bus.unregister_callback(registration_id)}))
        }
        "events.callback.plan" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let topic = args.get("topic").and_then(Value::as_str).unwrap_or("");
            let bus = reg
                .event_buses
                .get(handle)
                .ok_or("Invalid event bus handle")?;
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
                .ok_or("events.callback.failure requires event_id")?;
            let topic = args
                .get("topic")
                .and_then(Value::as_str)
                .ok_or("events.callback.failure requires topic")?;
            let handler_label = args
                .get("handler_label")
                .and_then(Value::as_str)
                .filter(|label| !label.is_empty())
                .ok_or("events.callback.failure requires handler_label")?;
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
                .ok_or("events.record_failure requires a failure object")?;
            record_failure(reg, handle, failure)?;
            Ok(json!({"recorded": true}))
        }
        "events.failures" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let buffer = reg
                .event_failures
                .get(handle)
                .ok_or("Invalid event bus handle")?
                .clone();
            let rows = buffer.lock().rows.iter().cloned().collect::<Vec<_>>();
            Ok(json!({"failures": rows}))
        }
        "events.clear_failures" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let buffer = reg
                .event_failures
                .get(handle)
                .ok_or("Invalid event bus handle")?
                .clone();
            buffer.lock().rows.clear();
            Ok(json!({"cleared": true}))
        }
        "events.publish" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let bus = reg
                .event_buses
                .get(handle)
                .ok_or("Invalid event bus handle")?;
            let topic = args.get("topic").and_then(Value::as_str).unwrap_or("");
            let payload = args
                .get("payload")
                .cloned()
                .unwrap_or(Value::Null)
                .to_string();
            let source = args
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or(crate::events::DEFAULT_EVENT_SOURCE);
            let (event, delivered) = bus.publish_event(topic, source, &payload);
            Ok(json!({"delivered": delivered, "event": event}))
        }
        "events.publish_batch" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let bus = reg
                .event_buses
                .get(handle)
                .ok_or("Invalid event bus handle")?;
            let events = args
                .get("events")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let owned = events
                .iter()
                .map(|e| {
                    (
                        e.get("topic")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        e.get("payload").cloned().unwrap_or(Value::Null).to_string(),
                    )
                })
                .collect::<Vec<_>>();
            let refs = owned
                .iter()
                .map(|(topic, payload)| (topic.as_str(), payload.as_str()))
                .collect::<Vec<_>>();
            let source = args
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or(crate::events::DEFAULT_EVENT_SOURCE);
            let (published, delivered) = bus.publish_batch_with_source(&refs, source);
            Ok(json!({"delivered": delivered, "events": published}))
        }
        "events.subscribe" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let bus = reg
                .event_buses
                .get(handle)
                .ok_or("Invalid event bus handle")?;
            let pattern = args
                .get("pattern")
                .and_then(Value::as_str)
                .unwrap_or(crate::events::DEFAULT_EVENT_SUBSCRIPTION_PATTERN);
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
            let receiver = reg
                .event_subscriptions
                .get(subscription)
                .ok_or("Invalid event subscription")?
                .2
                .clone();
            let limit = match args.get("limit") {
                None | Some(Value::Null) => crate::events::DEFAULT_EVENT_POLL_LIMIT,
                Some(value) => value
                    .as_u64()
                    .and_then(|number| usize::try_from(number).ok())
                    .ok_or_else(|| "limit must be a non-negative integer".to_string())?,
            }
            .clamp(1, 1000);
            let mut messages = Vec::new();
            let mut lagged = 0_u64;
            let mut receiver = receiver.lock();
            for _ in 0..limit {
                match receiver.try_recv() {
                    Ok(payload) => messages.push(payload),
                    Err(tokio::sync::broadcast::error::TryRecvError::Lagged(n)) => lagged += n,
                    Err(
                        tokio::sync::broadcast::error::TryRecvError::Empty
                        | tokio::sync::broadcast::error::TryRecvError::Closed,
                    ) => break,
                }
            }
            Ok(json!({"messages": messages, "lagged": lagged}))
        }
        "events.history" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let bus = reg
                .event_buses
                .get(handle)
                .ok_or("Invalid event bus handle")?;
            Ok(json!({"events": bus.history()}))
        }
        "events.clear_history" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let bus = reg
                .event_buses
                .get(handle)
                .ok_or("Invalid event bus handle")?;
            bus.clear_history();
            Ok(json!({"cleared": true}))
        }
        "events.inbox" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let bus = reg
                .event_buses
                .get(handle)
                .ok_or("Invalid event bus handle")?;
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
            let removed = reg.event_subscriptions.remove(subscription);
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
                .ok_or("Invalid event bus handle")?;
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
        .ok_or("Invalid event bus handle")?
        .clone();
    let fields = failure
        .as_object_mut()
        .ok_or("Event delivery failure must be an object")?;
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
            assert_eq!(error, "limit must be a non-negative integer");
        }
    }
}
