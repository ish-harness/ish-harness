use super::{
    handles::{OTelExporter, UniversalHandleRegistry},
    ish_invoke_json, shared_ffi_runtime,
};
use crate::{
    interceptors::{
        LifecycleContext, LifecycleEntity, LifecycleEvent, LifecycleObserver, MetricsAccumulator,
    },
    runner::RunnerConfig,
};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ObserverKind {
    Metrics,
    OtelExporter,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ObserverSpec {
    kind: ObserverKind,
    handle: String,
    events: Option<Vec<LifecycleEvent>>,
    entity_types: Option<Vec<LifecycleEntity>>,
}

enum Sink {
    Metrics(MetricsAccumulator),
    OtelExporter(Arc<Mutex<OTelExporter>>),
}

struct BuiltinObserver {
    sink: Sink,
    events: Option<Vec<LifecycleEvent>>,
    entity_types: Option<Vec<LifecycleEntity>>,
}

struct ObserverChain {
    host: Option<Arc<dyn LifecycleObserver>>,
    builtins: Vec<BuiltinObserver>,
}

#[async_trait::async_trait]
impl LifecycleObserver for ObserverChain {
    async fn dispatch(
        &self,
        event: LifecycleEvent,
        context: &mut LifecycleContext,
        chunk: Option<&str>,
    ) -> Result<(), String> {
        if let Some(host) = &self.host {
            host.dispatch(event, context, chunk).await?;
        }
        if !matches!(
            event,
            LifecycleEvent::AfterModel
                | LifecycleEvent::AfterTool
                | LifecycleEvent::ModelError
                | LifecycleEvent::ToolError
        ) {
            return Ok(());
        }
        let request = json!({"event": event, "context": context});
        for observer in &self.builtins {
            if observer
                .events
                .as_ref()
                .is_some_and(|events| !events.contains(&event))
                || observer
                    .entity_types
                    .as_ref()
                    .is_some_and(|entities| !entities.contains(&context.entity_type))
            {
                continue;
            }
            match &observer.sink {
                Sink::Metrics(metrics) => metrics.on_lifecycle(&request),
                Sink::OtelExporter(exporter) => {
                    record_otel_lifecycle(exporter, &request);
                }
            }
        }
        Ok(())
    }

    fn dispatch_chunk(&self, context: &LifecycleContext, chunk: &str) -> Result<(), String> {
        match &self.host {
            Some(host) => host.dispatch_chunk(context, chunk),
            None => Ok(()),
        }
    }
}

/// Attach the ordered built-in observability sinks from a shared agent request.
/// The existing host callback, if configured, sees each event first.
pub fn configure_agent_lifecycle_observers(
    args: &Value,
    registry: &UniversalHandleRegistry,
    config: &mut RunnerConfig,
) -> Result<(), String> {
    let Some(specs) = args
        .get("lifecycle_observers")
        .filter(|specs| !specs.is_null())
    else {
        return Ok(());
    };
    let specs: Vec<ObserverSpec> = serde_json::from_value(specs.clone()).map_err(|error| {
        super::invalid_argument(format!(
            "Invalid lifecycle_observers configuration: {error}"
        ))
    })?;
    if specs.is_empty() {
        return Ok(());
    }
    let builtins = specs
        .into_iter()
        .map(|spec| {
            let sink = match spec.kind {
                ObserverKind::Metrics => Sink::Metrics(
                    registry
                        .metrics
                        .get(&spec.handle)
                        .ok_or("Invalid lifecycle metrics handle")?
                        .clone(),
                ),
                ObserverKind::OtelExporter => Sink::OtelExporter(
                    registry
                        .otel_exporters
                        .get(&spec.handle)
                        .ok_or("Invalid lifecycle OTel exporter handle")?
                        .clone(),
                ),
            };
            Ok(BuiltinObserver {
                sink,
                events: spec.events,
                entity_types: spec.entity_types,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let host = config.lifecycle_observer.take();
    config.lifecycle_observer = Some(Arc::new(ObserverChain { host, builtins }));
    Ok(())
}

/// The `agent.run` lifecycle observer for a metrics or OTel exporter handle (`metrics.observer`,
/// `otel.exporter.observer`): `{kind, handle, events?, entity_types?}`, validated exactly as
/// `agent.run` validates `lifecycle_observers`, so a host never assembles the descriptor itself.
pub(super) fn observer_descriptor(
    kind: &str,
    args: &Value,
    registry: &UniversalHandleRegistry,
) -> Result<Value, String> {
    let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
    let known = match kind {
        "metrics" => registry.metrics.contains_key(handle),
        _ => registry.otel_exporters.contains_key(handle),
    };
    if !known {
        return Err(if kind == "metrics" {
            "Invalid metrics handle".into()
        } else {
            "Invalid OTel exporter handle".into()
        });
    }
    let mut observer = json!({"kind": kind, "handle": handle});
    for field in ["events", "entity_types"] {
        if let Some(value) = args.get(field).filter(|value| !value.is_null()) {
            observer[field] = value.clone();
        }
    }
    serde_json::from_value::<ObserverSpec>(observer.clone())
        .map_err(|error| super::invalid_argument(format!("Invalid lifecycle observer: {error}")))?;
    Ok(json!({"observer": observer}))
}

pub(super) fn record_otel_lifecycle(exporter: &Mutex<OTelExporter>, request: &Value) -> Value {
    let event = request.get("event").and_then(Value::as_str).unwrap_or("");
    if !matches!(
        event,
        "after_model" | "after_tool" | "model_error" | "tool_error"
    ) {
        return json!({"recorded": false});
    }
    let mut cfg = exporter.lock();
    if cfg.disabled || cfg.cancellation.is_cancelled() {
        return json!({"recorded": false});
    }
    let context = request.get("context").cloned().unwrap_or(Value::Null);
    let span_request = json!({"context": context, "service_name": cfg.service_name,
        "mode": cfg.mode, "genai": cfg.genai, "now_ns": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos().min(u64::MAX as u128) as u64).unwrap_or(0)});
    let span_text = ish_invoke_json("otel.lifecycle_span", &span_request.to_string());
    let span_envelope: Value = serde_json::from_str(&span_text).unwrap_or(Value::Null);
    let Some(span) = span_envelope
        .get("data")
        .filter(|_| span_envelope.get("ok").and_then(Value::as_bool) == Some(true))
        .cloned()
    else {
        return json!({"recorded": false});
    };
    if cfg.export_to_memory {
        cfg.spans.push(span);
        return json!({"recorded": true});
    }
    let endpoint = cfg.endpoint.clone();
    let client = cfg.client.clone();
    let service_name = cfg.service_name.clone();
    let cancellation = cfg.cancellation.clone();
    let permit = match cfg.in_flight.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => return json!({"recorded": false, "dropped": true}),
    };
    drop(cfg);
    let payload_text = ish_invoke_json(
        "otel.export_payload",
        &json!({"service_name": service_name, "spans": [span]}).to_string(),
    );
    let envelope: Value = serde_json::from_str(&payload_text).unwrap_or(Value::Null);
    let Some(payload) = envelope
        .get("data")
        .filter(|_| envelope.get("ok").and_then(Value::as_bool) == Some(true))
        .cloned()
    else {
        return json!({"recorded": false});
    };
    if let Ok(body) = serde_json::to_vec(&payload) {
        shared_ffi_runtime().spawn(async move {
            let _permit = permit;
            tokio::select! {
                _ = cancellation.cancelled() => {},
                sent = client
                    .post(endpoint)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(body)
                    .send() => {
                    // The client follows no redirect (its headers can hold API keys): a 3xx
                    // ends the export with an error naming the status and target.
                    if let Some(refused) = sent.ok().as_ref().and_then(super::redirect_refusal) {
                        tracing::warn!("OTel export failed: {refused}");
                    }
                },
            }
        });
    }
    json!({"recorded": true})
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestHost;

    #[async_trait::async_trait]
    impl LifecycleObserver for TestHost {
        async fn dispatch(
            &self,
            _event: LifecycleEvent,
            context: &mut LifecycleContext,
            _chunk: Option<&str>,
        ) -> Result<(), String> {
            context.duration_ms = Some(12.0);
            Ok(())
        }
    }

    #[tokio::test]
    async fn lifecycle_observers_filter_and_see_host_context_changes() {
        let registry = UniversalHandleRegistry::default();
        let metrics = MetricsAccumulator::default();
        let unselected_metrics = MetricsAccumulator::default();
        let handle = registry.register_metrics(metrics.clone());
        let unselected_handle = registry.register_metrics(unselected_metrics.clone());
        let mut config = RunnerConfig {
            lifecycle_observer: Some(Arc::new(TestHost)),
            ..RunnerConfig::default()
        };
        let request = json!({"lifecycle_observers": [
            {"kind": "metrics", "handle": handle, "events": ["after_tool"]},
            {"kind": "metrics", "handle": unselected_handle, "entity_types": ["model"]},
            {"kind": "metrics", "handle": unselected_handle, "events": []},
            {"kind": "metrics", "handle": handle, "entity_types": ["tool"]},
        ]});
        configure_agent_lifecycle_observers(&request, &registry, &mut config).unwrap();
        let observer = config.lifecycle_observer.unwrap();
        let mut context = LifecycleContext::new("trace", LifecycleEntity::Tool, "greet", None);
        observer
            .dispatch(LifecycleEvent::BeforeTool, &mut context, None)
            .await
            .unwrap();
        assert!(metrics.snapshot().calls.is_empty());
        observer
            .dispatch(LifecycleEvent::AfterTool, &mut context, None)
            .await
            .unwrap();
        let stats = metrics.snapshot();
        assert_eq!(stats.calls["tool"], 2);
        assert_eq!(stats.total_duration_ms, 24.0);
        assert!(unselected_metrics.snapshot().calls.is_empty());
    }

    #[test]
    fn lifecycle_observers_reject_wrong_handle_kind_and_invalid_filters() {
        let registry = UniversalHandleRegistry::default();
        let handle = registry.register_metrics(MetricsAccumulator::default());
        let mut config = RunnerConfig::default();
        for bad_spec in [
            json!({"kind": "otel_exporter", "handle": handle}),
            json!({"kind": "metrics", "handle": handle, "events": ["unsupported"]}),
            json!({"kind": "metrics", "handle": handle, "entity_types": "tool"}),
        ] {
            let request = json!({"lifecycle_observers": [bad_spec]});
            assert!(configure_agent_lifecycle_observers(&request, &registry, &mut config).is_err());
            assert!(config.lifecycle_observer.is_none());
        }
    }
}
