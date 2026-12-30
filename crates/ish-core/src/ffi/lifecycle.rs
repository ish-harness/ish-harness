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
use std::collections::VecDeque;
use std::sync::Arc;
use tracing::instrument::WithSubscriber;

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
                        .ok_or_else(|| {
                            crate::ffi::invalid_argument("Invalid lifecycle metrics handle")
                        })?
                        .clone(),
                ),
                ObserverKind::OtelExporter => Sink::OtelExporter(
                    registry
                        .otel_exporters
                        .get(&spec.handle)
                        .ok_or_else(|| {
                            crate::ffi::invalid_argument("Invalid lifecycle OTel exporter handle")
                        })?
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
            crate::ffi::invalid_argument("Invalid metrics handle")
        } else {
            crate::ffi::invalid_argument("Invalid OTel exporter handle")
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

/// The most spans an exporter with `export_to_memory` keeps, the bounds of an A2A message log.
const MAX_SPANS_IN_MEMORY: usize = crate::protocols::DEFAULT_A2A_MESSAGE_LOG_CAPACITY;
/// The most bytes of JSON text the kept spans hold together.
const MAX_SPAN_BYTES_IN_MEMORY: usize = crate::protocols::DEFAULT_A2A_MESSAGE_LOG_MAX_BYTES;

/// The spans an exporter keeps in memory until its handle closes. A new span that does not fit
/// drops the oldest ones; a span larger than the byte limit by itself is not kept.
#[derive(Default)]
pub(crate) struct SpanLog {
    /// Each span with the bytes of its JSON text.
    spans: VecDeque<(Value, usize)>,
    bytes: usize,
    /// Spans not kept or no longer kept, since the exporter was made.
    dropped: u64,
}

impl SpanLog {
    /// Keeps `span`; `false` when it is too large to be kept at all.
    fn push(&mut self, span: Value) -> bool {
        let size = span.to_string().len();
        if size > MAX_SPAN_BYTES_IN_MEMORY {
            self.dropped += 1;
            return false;
        }
        while self.spans.len() >= MAX_SPANS_IN_MEMORY
            || self.bytes > MAX_SPAN_BYTES_IN_MEMORY - size
        {
            let Some((_, oldest)) = self.spans.pop_front() else {
                break;
            };
            self.bytes -= oldest;
            self.dropped += 1;
        }
        self.bytes += size;
        self.spans.push_back((span, size));
        true
    }

    /// What `otel.exporter.spans` answers: the kept spans, oldest first, and the dropped count.
    pub(super) fn snapshot(&self) -> Value {
        let spans: Vec<&Value> = self.spans.iter().map(|(span, _)| span).collect();
        json!({"spans": spans, "dropped": self.dropped})
    }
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
        if !cfg.spans.push(span) {
            return json!({"recorded": false, "dropped": true});
        }
        return json!({"recorded": true});
    }
    let endpoint = cfg.endpoint.clone();
    let client = cfg.client.clone();
    let service_name = cfg.service_name.clone();
    let cancellation = cfg.cancellation.clone();
    let failures = cfg.failures.clone();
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
        shared_ffi_runtime().spawn(
            async move {
                let _permit = permit;
                tokio::select! {
                    _ = cancellation.cancelled() => {},
                    sent = client
                        .post(endpoint)
                        .header(reqwest::header::CONTENT_TYPE, "application/json")
                        .body(body)
                        .send() => {
                        if let Some(reason) = export_failure(sent) {
                            failures.warn(&reason);
                        }
                    },
                }
            }
            // the warning goes where the recording call's events go
            .with_current_subscriber(),
        );
    }
    json!({"recorded": true})
}

/// Why an export did not arrive, in words that repeat nothing of the request: no key, no header
/// value and no path or query of the endpoint.
fn export_failure(sent: Result<reqwest::Response, reqwest::Error>) -> Option<String> {
    match sent {
        Ok(response) if response.status().is_success() => None,
        // The client follows no redirect (its headers can hold API keys): a 3xx ends the export
        // with an error naming the status and target.
        Ok(response) => Some(super::redirect_refusal(&response).unwrap_or_else(|| {
            format!("the endpoint answered HTTP {}", response.status().as_u16())
        })),
        Err(error) if error.is_timeout() => Some("the export timed out".into()),
        Err(error) if error.is_connect() => Some("could not connect to the endpoint".into()),
        Err(_) => Some("the request could not be sent".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffi::log_capture::Warnings;

    struct TestHost;

    /// The ids of the kept spans' names, and the dropped count, of an `otel.exporter.spans` answer.
    fn kept(log: &SpanLog) -> (Vec<u64>, u64) {
        let answer = log.snapshot();
        let ids = answer["spans"].as_array().unwrap();
        (
            ids.iter()
                .map(|span| span["id"].as_u64().unwrap())
                .collect(),
            answer["dropped"].as_u64().unwrap(),
        )
    }

    #[test]
    fn spans_kept_in_memory_are_limited_by_count_and_bytes() {
        let mut log = SpanLog::default();
        for id in 0..MAX_SPANS_IN_MEMORY as u64 + 3 {
            assert!(log.push(json!({"id": id})));
        }
        let (ids, dropped) = kept(&log);
        assert_eq!((ids.len(), dropped), (MAX_SPANS_IN_MEMORY, 3));
        assert_eq!(ids[0], 3);

        // Three spans of a little under a third of the byte limit fit, a fourth drops the oldest.
        let mut log = SpanLog::default();
        let text = "x".repeat(MAX_SPAN_BYTES_IN_MEMORY / 3 - 64);
        for id in 0..4_u64 {
            assert!(log.push(json!({"id": id, "text": text})));
        }
        assert_eq!(kept(&log), (vec![1, 2, 3], 1));
        // A span that could never fit is dropped itself and takes no other with it.
        let huge = "x".repeat(MAX_SPAN_BYTES_IN_MEMORY);
        assert!(!log.push(json!({"id": 4, "text": huge})));
        assert_eq!(kept(&log), (vec![1, 2, 3], 2));
    }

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

    /// Records `spans` tool spans with an exporter to `endpoint` and returns what was warned of
    /// once every export ended.
    fn warnings_of(endpoint: String, spans: usize) -> Vec<String> {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("x-api-key", "header-secret".parse().unwrap());
        let exporter = Mutex::new(OTelExporter {
            endpoint,
            headers: Default::default(),
            service_name: "test".into(),
            mode: "digest".into(),
            export_to_memory: false,
            disabled: false,
            genai: false,
            preset: None,
            export_timeout: 5.0,
            client: reqwest::Client::builder()
                .no_proxy()
                .default_headers(headers)
                .timeout(std::time::Duration::from_secs(5))
                .build()
                .unwrap(),
            spans: Default::default(),
            in_flight: Arc::new(tokio::sync::Semaphore::new(1)),
            cancellation: Default::default(),
            failures: Default::default(),
        });
        let context = json!({"trace_id": "t", "span_id": "s", "entity_type": "tool",
                             "entity_name": "greet"});
        let request = json!({"event": "after_tool", "context": context});
        let log = Warnings::default();
        let in_flight = exporter.lock().in_flight.clone();
        tracing::subscriber::with_default(log.clone(), || {
            for _ in 0..spans {
                assert_eq!(
                    record_otel_lifecycle(&exporter, &request),
                    json!({"recorded": true})
                );
                // one export at a time: its permit comes back when it ended
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while in_flight.available_permits() == 0 {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the export did not end"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
        });
        log.fields()
    }

    #[test]
    fn a_failed_export_is_logged_once_and_without_secrets() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let mut socket = socket.unwrap();
                let mut read = [0_u8; 16 * 1024];
                let _ = socket.read(&mut read);
                let _ = socket.write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let refused = warnings_of(format!("http://{address}/path-secret?key=query-secret"), 3);
        assert_eq!(
            refused,
            ["OTel export failed: the endpoint answered HTTP 401"]
        );

        // nothing listens on a port that was bound and closed again
        let closed = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let unreachable = warnings_of(format!("http://{closed}/path-secret?key=query-secret"), 1);
        assert_eq!(
            unreachable,
            ["OTel export failed: could not connect to the endpoint"]
        );
    }

    /// A header the exporter cannot send is named in a warning, never with its value.
    #[test]
    fn an_exporter_header_that_cannot_be_sent_is_reported_without_its_value() {
        let request = json!({"headers": {
            "x-good": "value-secret-1",
            "x-broken": "value-secret-2\n",
            "x-number": 3,
            "Authorization: value-secret-3": "value-secret-4",
        }});
        let log = Warnings::default();
        let created = tracing::subscriber::with_default(log.clone(), || {
            crate::ffi::ish_invoke_json("otel.exporter.create", &request.to_string())
        });
        assert!(created.contains("\"ok\":true"), "{created}");
        let warnings = log.fields().join("\n");
        assert_eq!(warnings.matches("is not sent").count(), 3, "{warnings}");
        for name in ["'x-broken'", "'x-number'", "its name"] {
            assert!(warnings.contains(name), "{warnings}");
        }
        assert!(!warnings.contains("value-secret"), "{warnings}");
    }
}
