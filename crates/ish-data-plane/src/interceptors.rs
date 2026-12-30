use parking_lot::RwLock;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Shared lifecycle events emitted around model and tool execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleEvent {
    BeforeModel,
    AfterModel,
    ModelError,
    ModelChunk,
    BeforeTool,
    AfterTool,
    ToolError,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleEntity {
    Agent,
    Model,
    Tool,
    Subagent,
    Workflow,
}

impl LifecycleEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BeforeModel => "before_model",
            Self::AfterModel => "after_model",
            Self::ModelError => "model_error",
            Self::ModelChunk => "model_chunk",
            Self::BeforeTool => "before_tool",
            Self::AfterTool => "after_tool",
            Self::ToolError => "tool_error",
        }
    }
}

/// Language-neutral context passed through the Rust lifecycle dispatcher.
/// Host SDKs adapt this stable payload to their native callback types.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct LifecycleContext {
    pub trace_id: String,
    pub entity_type: LifecycleEntity,
    pub entity_name: String,
    pub span_id: String,
    pub parent_span_id: Option<String>,
    pub input_payload: Option<serde_json::Value>,
    pub output_payload: Option<serde_json::Value>,
    pub error: Option<String>,
    pub started_at_unix_ms: u64,
    pub ended_at_unix_ms: Option<u64>,
    pub duration_ms: Option<f64>,
    pub metadata: serde_json::Value,
}

impl LifecycleContext {
    pub fn new(
        trace_id: impl Into<String>,
        entity_type: LifecycleEntity,
        entity_name: impl Into<String>,
        input_payload: Option<serde_json::Value>,
    ) -> Self {
        Self {
            trace_id: trace_id.into(),
            entity_type,
            entity_name: entity_name.into(),
            span_id: format!("span_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]),
            parent_span_id: None,
            input_payload,
            output_payload: None,
            error: None,
            started_at_unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |duration| {
                    duration.as_millis().min(u64::MAX as u128) as u64
                }),
            ended_at_unix_ms: None,
            duration_ms: None,
            metadata: serde_json::json!({}),
        }
    }

    pub fn complete(&mut self, output: Option<serde_json::Value>, error: Option<&str>) {
        let ended = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| {
                duration.as_millis().min(u64::MAX as u128) as u64
            });
        self.ended_at_unix_ms = Some(ended);
        self.duration_ms = Some(ended.saturating_sub(self.started_at_unix_ms) as f64);
        // Observers see the error text without a callback failure marker.
        self.error = error.map(|error| crate::callback_failure::strip(error).into_owned());
        if error.is_none() {
            self.output_payload = output;
        }
    }
}

/// Host callback boundary for the Rust-owned lifecycle contract.
#[async_trait::async_trait]
pub trait LifecycleObserver: Send + Sync {
    async fn dispatch(
        &self,
        event: LifecycleEvent,
        context: &mut LifecycleContext,
        chunk: Option<&str>,
    ) -> Result<(), String>;

    /// Stream chunk hooks are notifications because model backends deliver
    /// chunks through a synchronous callback. Async SDK adapters can enqueue
    /// these notifications without blocking the model stream.
    fn dispatch_chunk(&self, _context: &LifecycleContext, _chunk: &str) -> Result<(), String> {
        Ok(())
    }
}

/// The W3C Trace Context v00 fields used when entering ISH from an upstream
/// instrumented service. IDs are kept as lowercase hex so callers can pass
/// them directly to OTLP exporters without reimplementing parsing rules.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct TraceParent {
    pub version: String,
    pub trace_id: String,
    pub parent_id: String,
    pub trace_flags: String,
}

impl TraceParent {
    /// Parse the currently supported W3C version 00 traceparent format.
    /// Invalid or all-zero identifiers are rejected instead of silently
    /// creating a disconnected trace.
    pub fn parse(value: &str) -> Result<Self, &'static str> {
        if value.len() != 55 || !value.is_ascii() {
            return Err("traceparent must be 55 ASCII characters (version 00)");
        }
        let bytes = value.as_bytes();
        if bytes[2] != b'-' || bytes[35] != b'-' || bytes[52] != b'-' {
            return Err("traceparent separators are invalid");
        }
        let version = &value[0..2];
        let trace_id = &value[3..35];
        let parent_id = &value[36..52];
        let trace_flags = &value[53..55];
        if version != "00" {
            return Err("only W3C traceparent version 00 is supported");
        }
        if !trace_id.bytes().all(|b| b.is_ascii_hexdigit())
            || !parent_id.bytes().all(|b| b.is_ascii_hexdigit())
            || !trace_flags.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("traceparent fields must be hexadecimal");
        }
        if trace_id.bytes().all(|b| b == b'0') || parent_id.bytes().all(|b| b == b'0') {
            return Err("traceparent trace and parent IDs must be non-zero");
        }
        Ok(Self {
            version: version.to_ascii_lowercase(),
            trace_id: trace_id.to_ascii_lowercase(),
            parent_id: parent_id.to_ascii_lowercase(),
            trace_flags: trace_flags.to_ascii_lowercase(),
        })
    }

    /// Format validated IDs as a canonical W3C version 00 header.
    pub fn format(
        trace_id: &str,
        parent_id: &str,
        trace_flags: &str,
    ) -> Result<String, &'static str> {
        let value = format!("00-{trace_id}-{parent_id}-{trace_flags}");
        Self::parse(&value)?;
        Ok(value.to_ascii_lowercase())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct TraceContext {
    pub traceparent: TraceParent,
    pub tracestate: Option<String>,
}

impl TraceContext {
    /// Parse the header-shaped trace context supplied to a native runner.
    pub fn parse_headers(value: &serde_json::Value) -> Result<Self, &'static str> {
        let object = value
            .as_object()
            .ok_or("trace_context must be an object with traceparent and optional tracestate")?;
        if object
            .keys()
            .any(|key| !matches!(key.as_str(), "traceparent" | "tracestate"))
        {
            return Err("trace_context only accepts traceparent and tracestate");
        }
        let traceparent = object
            .get("traceparent")
            .and_then(serde_json::Value::as_str)
            .ok_or("trace_context.traceparent must be a string")?;
        let tracestate = match object.get("tracestate") {
            None | Some(serde_json::Value::Null) => None,
            Some(value) => Some(
                value
                    .as_str()
                    .ok_or("trace_context.tracestate must be a string or None")?,
            ),
        };
        Self::parse(traceparent, tracestate)
    }

    pub fn parse(traceparent: &str, tracestate: Option<&str>) -> Result<Self, &'static str> {
        let traceparent = TraceParent::parse(traceparent)?;
        let tracestate = tracestate.map(str::trim).filter(|value| !value.is_empty());
        if let Some(state) = tracestate {
            if state.len() > 512 || !state.is_ascii() {
                return Err("tracestate must be at most 512 ASCII bytes");
            }
            let members: Vec<&str> = state.split(',').map(str::trim).collect();
            if members.is_empty() || members.len() > 32 || members.iter().any(|m| m.is_empty()) {
                return Err("tracestate must contain 1 to 32 non-empty members");
            }
            let mut keys = std::collections::HashSet::new();
            for member in members {
                let Some((key, value)) = member.split_once('=') else {
                    return Err("tracestate members must use key=value form");
                };
                if !valid_tracestate_key(key)
                    || !keys.insert(key)
                    || value.is_empty()
                    || value.len() > 256
                    || value.ends_with(' ')
                    || !value
                        .bytes()
                        .all(|b| (0x20..=0x7e).contains(&b) && b != b',' && b != b'=')
                {
                    return Err("tracestate member key or value is invalid");
                }
            }
        }
        Ok(Self {
            traceparent,
            tracestate: tracestate.map(str::to_string),
        })
    }

    /// Make a child context for a newly created span. The child ID must be a
    /// fresh, non-zero 16-hex ID; the inbound parent ID is never reused.
    pub fn child(&self, child_span_id: &str) -> Result<Self, &'static str> {
        let formatted_child = TraceParent::format(
            &self.traceparent.trace_id,
            child_span_id,
            &self.traceparent.trace_flags,
        )?;
        let parsed_child = TraceParent::parse(&formatted_child)?;
        if parsed_child.parent_id == self.traceparent.parent_id {
            return Err("child span ID must differ from its parent ID");
        }
        Ok(Self {
            traceparent: parsed_child,
            tracestate: self.tracestate.clone(),
        })
    }

    pub fn traceparent_header(&self) -> String {
        format!(
            "{}-{}-{}-{}",
            self.traceparent.version,
            self.traceparent.trace_id,
            self.traceparent.parent_id,
            self.traceparent.trace_flags
        )
    }
}

fn valid_tracestate_key(key: &str) -> bool {
    if key.is_empty() || key.len() > 256 || !key.is_ascii() {
        return false;
    }
    let mut parts = key.split('@');
    let left = parts.next().unwrap_or_default();
    let right = parts.next();
    if parts.next().is_some() || left.is_empty() {
        return false;
    }
    let simple = |s: &str| {
        s.bytes().all(|b| {
            b.is_ascii_lowercase()
                || b.is_ascii_digit()
                || b == b'_'
                || b == b'-'
                || b == b'*'
                || b == b'/'
        })
    };
    if right.is_some_and(|r| {
        r.is_empty()
            || !r.bytes().all(|b| {
                b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || b == b'_'
                    || b == b'-'
                    || b == b'*'
                    || b == b'/'
            })
    }) {
        return false;
    }
    simple(left)
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct CycleRecord {
    pub tool_name: String,
    pub count: usize,
    pub payload: serde_json::Value,
    pub timestamp: f64,
}

/// The most cycle records a detector keeps, each with a copy of its call's arguments; the oldest go first.
pub const MAX_CYCLE_RECORDS: usize = 100;

#[derive(Default)]
struct CycleDetectorInner {
    history: Vec<(String, String)>,
    detected_cycles: VecDeque<CycleRecord>,
}

#[derive(Clone)]
pub struct CycleDetector {
    pub max_repeated_calls: usize,
    pub window_size: usize,
    inner: Arc<RwLock<CycleDetectorInner>>,
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct MetricsSnapshot {
    pub calls: HashMap<String, u64>,
    pub errors: u64,
    pub total_duration_ms: f64,
}

#[derive(Clone, Default)]
pub struct MetricsAccumulator {
    state: Arc<RwLock<MetricsSnapshot>>,
}

impl MetricsAccumulator {
    pub fn on_lifecycle(&self, request: &serde_json::Value) {
        let context = request.get("context").unwrap_or(&serde_json::Value::Null);
        if let Some(phase) = request.get("phase").and_then(serde_json::Value::as_str) {
            match phase {
                "after" => self.record_context_call(context),
                "error" => self.record_error(),
                _ => {}
            }
            return;
        }

        let event = request
            .get("event")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        match event {
            "after_model" | "after_tool" => self.record_context_call(context),
            "model_error" | "tool_error" => self.record_error(),
            _ => {}
        }
    }

    fn record_context_call(&self, context: &serde_json::Value) {
        self.record_call(
            context
                .get("entity_type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(""),
            context
                .get("duration_ms")
                .and_then(serde_json::Value::as_f64),
        );
    }

    pub fn record_call(&self, entity_type: &str, duration_ms: Option<f64>) {
        let mut state = self.state.write();
        *state.calls.entry(entity_type.to_string()).or_default() += 1;
        if let Some(duration) = duration_ms {
            state.total_duration_ms += duration;
        }
    }

    pub fn record_error(&self) {
        self.state.write().errors += 1;
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        self.state.read().clone()
    }
}

#[cfg(test)]
mod metrics_lifecycle_tests {
    use super::MetricsAccumulator;
    use serde_json::json;

    #[test]
    fn rust_resolves_interceptor_phases_from_lifecycle_context() {
        let metrics = MetricsAccumulator::default();
        metrics.on_lifecycle(&json!({
            "phase": "after",
            "context": {"entity_type": "model", "duration_ms": 12.5}
        }));
        metrics.on_lifecycle(&json!({
            "phase": "after",
            "context": {"entity_type": "tool", "duration_ms": 3.0}
        }));
        metrics.on_lifecycle(&json!({"phase": "error", "context": {}}));

        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.calls.get("model"), Some(&1));
        assert_eq!(snapshot.calls.get("tool"), Some(&1));
        assert_eq!(snapshot.errors, 1);
        assert_eq!(snapshot.total_duration_ms, 15.5);
    }
}

#[cfg(test)]
mod cycle_record_tests {
    use super::{CycleDetector, MAX_CYCLE_RECORDS};

    #[test]
    fn a_long_repeat_keeps_only_the_latest_cycle_records() {
        let detector = CycleDetector::new(2, 1000);
        for _ in 0..MAX_CYCLE_RECORDS + 50 {
            detector.record_and_check_payload("search", r#"{"query":"same"}"#);
        }
        let records = detector.detected_cycles();
        assert_eq!(records.len(), MAX_CYCLE_RECORDS);
        assert_eq!(records.first().unwrap().count, 51);
        assert_eq!(records.last().unwrap().count, MAX_CYCLE_RECORDS + 50);
    }
}

/// Canonical user-facing message for a repeated identical tool call.
/// `action == "warn"` yields the warning wording; anything else the error wording.
pub fn cycle_detection_message(tool_name: &str, repeated_calls: usize, action: &str) -> String {
    if action == "warn" {
        format!("Warning: Tool '{tool_name}' invoked {repeated_calls} times identically.")
    } else {
        format!("Infinite cycle detected: Tool '{tool_name}' invoked {repeated_calls} times with identical arguments.")
    }
}

impl CycleDetector {
    pub fn new(max_repeated_calls: usize, window_size: usize) -> Self {
        Self {
            max_repeated_calls,
            window_size,
            inner: Arc::new(RwLock::new(CycleDetectorInner::default())),
        }
    }

    pub fn record_and_check(&self, tool_name: &str, payload_hash: &str) -> (bool, usize) {
        let (cycle, count, _) = self.record_internal(tool_name, payload_hash, false);
        (cycle, count)
    }

    pub fn record_and_check_payload(
        &self,
        tool_name: &str,
        payload_json: &str,
    ) -> (bool, usize, Option<CycleRecord>) {
        self.record_internal(tool_name, payload_json, true)
    }

    fn record_internal(
        &self,
        tool_name: &str,
        payload: &str,
        capture: bool,
    ) -> (bool, usize, Option<CycleRecord>) {
        let mut inner = self.inner.write();
        let start = inner.history.len().saturating_sub(self.window_size);
        let matches = inner.history[start..]
            .iter()
            .filter(|(tn, ph)| tn == tool_name && ph == payload)
            .count();
        let total = matches + 1;
        inner
            .history
            .push((tool_name.to_string(), payload.to_string()));
        if inner.history.len() > self.window_size * 2 {
            let keep_from = inner.history.len() - self.window_size;
            inner.history.drain(0..keep_from);
        }
        let is_cycle = total >= self.max_repeated_calls;
        let record = if is_cycle && capture {
            let payload_value = serde_json::from_str(payload)
                .unwrap_or_else(|_| serde_json::Value::String(payload.to_string()));
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_secs_f64())
                .unwrap_or_default();
            let record = CycleRecord {
                tool_name: tool_name.to_string(),
                count: total,
                payload: payload_value,
                timestamp,
            };
            if inner.detected_cycles.len() == MAX_CYCLE_RECORDS {
                inner.detected_cycles.pop_front();
            }
            inner.detected_cycles.push_back(record.clone());
            Some(record)
        } else {
            None
        };
        (is_cycle, total, record)
    }

    /// The latest [`MAX_CYCLE_RECORDS`] repeats that reached the limit, oldest first.
    pub fn detected_cycles(&self) -> Vec<CycleRecord> {
        self.inner.read().detected_cycles.iter().cloned().collect()
    }
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub struct GuardrailChecker {
    pub denied_commands: Vec<String>,
    pub blocked_keywords: Vec<String>,
}

impl GuardrailChecker {
    pub fn new(denied_commands: Vec<String>, blocked_keywords: Vec<String>) -> Self {
        Self {
            denied_commands: denied_commands
                .into_iter()
                .map(|s| normalize_guardrail_text(&s))
                .collect(),
            blocked_keywords: blocked_keywords
                .into_iter()
                .map(|s| normalize_guardrail_text(&s))
                .collect(),
        }
    }

    pub fn check(&self, payload_str: &str) -> Option<(String, String)> {
        let low = normalize_guardrail_text(payload_str);
        // An entry that is empty or blank names nothing, as in the other lists of what to match; every text holds it.
        let names = |entry: &&String| !entry.trim().is_empty();
        for d in self.denied_commands.iter().filter(names) {
            if low.contains(d) {
                return Some((
                    "security_policy".to_string(),
                    format!("Security Policy Violation: Command '{}' is blocked.", d),
                ));
            }
        }
        for k in self.blocked_keywords.iter().filter(names) {
            if low.contains(k) {
                return Some((
                    "content_policy".to_string(),
                    format!(
                        "Content Policy Violation: Keyword '{}' is not permitted.",
                        k
                    ),
                ));
            }
        }
        None
    }

    pub fn normalize(&mut self) {
        self.denied_commands
            .iter_mut()
            .for_each(|value| *value = normalize_guardrail_text(value));
        self.blocked_keywords
            .iter_mut()
            .for_each(|value| *value = normalize_guardrail_text(value));
    }
}

fn normalize_guardrail_text(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Run an ordered collection of guardrail checkers for one stage and return
/// the first structured violation. CoreRunner and host-language adapters use
/// this same function so checker ordering and violation details stay aligned.
pub fn check_guardrail_checkers(
    checkers: &[GuardrailChecker],
    stage: &str,
    payload: &str,
) -> Option<(String, String, String)> {
    checkers.iter().find_map(|checker| {
        checker
            .check(payload)
            .map(|(violation_type, message)| (stage.to_string(), violation_type, message))
    })
}

pub fn to_otel_hex(val: &str, len: usize) -> String {
    let clean = val.replace('-', "").replace("tr_", "").replace("span_", "");
    if clean.len() >= len && clean.chars().all(|c| c.is_ascii_hexdigit()) {
        return clean[..len].to_string();
    }
    let mut hasher = Sha256::new();
    hasher.update(val.as_bytes());
    let hex_str = hex::encode(hasher.finalize());
    hex_str[..len].to_string()
}

pub fn project_otel_value(val: &serde_json::Value, mode: &str) -> serde_json::Value {
    if mode == "none" {
        return serde_json::Value::String("[REDACTED]".to_string());
    }
    if val.is_null() || mode == "full" {
        return val.clone();
    }
    match val {
        serde_json::Value::String(s) => {
            if s.starts_with("$DATA:") || s.starts_with("$BLOB:") {
                serde_json::Value::String(format!("{} [virtual-plane digest]", s))
            } else if s.chars().count() > 1024 {
                let prefix: String = s.chars().take(120).collect();
                let clean = prefix.trim().replace('\n', " ");
                serde_json::Value::String(format!(
                    "{}... [truncated: {} chars]",
                    clean,
                    s.chars().count()
                ))
            } else {
                serde_json::Value::String(s.clone())
            }
        }
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                out.insert(k.clone(), project_otel_value(v, mode));
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(arr) => {
            if arr.len() > 20 {
                let mut out: Vec<serde_json::Value> = arr[..10]
                    .iter()
                    .map(|x| project_otel_value(x, mode))
                    .collect();
                out.push(serde_json::Value::String(format!(
                    "... +{} items",
                    arr.len() - 10
                )));
                serde_json::Value::Array(out)
            } else {
                serde_json::Value::Array(arr.iter().map(|x| project_otel_value(x, mode)).collect())
            }
        }
        other => other.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn build_otlp_span_json(
    _service_name: &str,
    trace_export_data: &str,
    trace_id: &str,
    span_id: &str,
    parent_span_id: Option<&str>,
    entity_type: &str,
    entity_name: &str,
    duration_ms: Option<f64>,
    error: Option<&str>,
    attrs_map: HashMap<String, serde_json::Value>,
    now_ns: u64,
) -> serde_json::Value {
    let dur_ns = (duration_ms.unwrap_or(50.0) * 1_000_000.0) as u64;
    let start_ns = now_ns.saturating_sub(dur_ns);

    // Sorted by key: a span's attributes are the same list on every run and for every host.
    let mut sorted: Vec<(String, serde_json::Value)> = attrs_map.into_iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut attributes = Vec::new();
    for (k, raw_v) in sorted {
        // Service identity is resource metadata, not user payload; keep it
        // intact even when payload export is disabled/redacted.
        let proj = if k == "service.name" {
            raw_v.clone()
        } else {
            project_otel_value(&raw_v, trace_export_data)
        };
        let val_obj = match proj {
            serde_json::Value::Bool(b) => serde_json::json!({"boolValue": b}),
            serde_json::Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    serde_json::json!({"intValue": i.to_string()})
                } else {
                    serde_json::json!({"doubleValue": n.as_f64().unwrap_or(0.0)})
                }
            }
            serde_json::Value::String(s) => serde_json::json!({"stringValue": s}),
            other => serde_json::json!({"stringValue": other.to_string()}),
        };
        attributes.push(serde_json::json!({"key": k, "value": val_obj}));
    }

    serde_json::json!({
        "traceId": to_otel_hex(trace_id, 32),
        "spanId": to_otel_hex(span_id, 16),
        "parentSpanId": parent_span_id.map(|p| to_otel_hex(p, 16)).unwrap_or_default(),
        "name": format!("{}:{}", entity_type, entity_name),
        "kind": 1,
        "startTimeUnixNano": start_ns.to_string(),
        "endTimeUnixNano": now_ns.to_string(),
        "attributes": attributes,
        "status": {"code": if error.is_some() { 2 } else { 1 }}
    })
}

#[cfg(test)]
mod guardrail_stage_tests {
    use super::{check_guardrail_checkers, GuardrailChecker};

    #[test]
    fn ordered_stage_check_returns_the_same_first_violation_details() {
        let checkers = [
            GuardrailChecker::new(vec![], vec!["blocked-keyword".into()]),
            GuardrailChecker::new(vec!["rm -rf".into()], vec![]),
        ];

        assert_eq!(
            check_guardrail_checkers(&checkers, "tool_output", "blocked-keyword and rm -rf"),
            Some((
                "tool_output".into(),
                "content_policy".into(),
                "Content Policy Violation: Keyword 'blocked-keyword' is not permitted.".into(),
            ))
        );
    }

    #[test]
    fn guardrails_collapse_whitespace_before_substring_matching() {
        // Regression for the original mismatch: configured `rm -rf` did not
        // match uppercase `RM   -RF` because the old checker only lowercased.
        // This is a text heuristic, not a shell-command security boundary.
        let checker = GuardrailChecker::new(vec!["rm -rf".into()], vec![]);
        assert_eq!(
            checker.check("RM   -RF /tmp/data"),
            Some((
                "security_policy".to_string(),
                "Security Policy Violation: Command 'rm -rf' is blocked.".to_string(),
            ))
        );
        assert!(checker.check("rm\t   -rf /tmp/data").is_some());
        assert!(checker.check("printf harmless").is_none());
    }
}

#[cfg(test)]
mod lifecycle_contract_tests {
    use super::{LifecycleContext, LifecycleEntity, LifecycleEvent};

    #[test]
    fn lifecycle_contract_uses_stable_names_and_round_trips_mutable_payloads() {
        let mut context = LifecycleContext::new(
            "trace-1",
            LifecycleEntity::Tool,
            "lookup",
            Some(serde_json::json!({"query": "before"})),
        );
        context.input_payload = Some(serde_json::json!({"query": "after"}));
        context.complete(Some(serde_json::json!({"value": 42})), None);

        let value = serde_json::to_value(&context).unwrap();
        assert_eq!(LifecycleEvent::BeforeTool.as_str(), "before_tool");
        assert_eq!(value["entity_type"], "tool");
        assert_eq!(value["input_payload"]["query"], "after");
        assert_eq!(value["output_payload"]["value"], 42);
        assert!(value["duration_ms"].as_f64().unwrap() >= 0.0);
        let decoded: LifecycleContext = serde_json::from_value(value).unwrap();
        assert_eq!(decoded.entity_type, LifecycleEntity::Tool);
    }
}

#[cfg(test)]
mod trace_context_header_tests {
    use super::TraceContext;
    use serde_json::json;

    #[test]
    fn trace_context_headers_validate_shape_and_canonicalize_parent() {
        let header = "00-4BF92F3577B34DA6A3CE929D0E0E4736-00F067AA0BA902B7-01";
        let context = TraceContext::parse_headers(&json!({
            "traceparent": header,
            "tracestate": null
        }))
        .unwrap();
        assert_eq!(
            context.traceparent.trace_id,
            "4bf92f3577b34da6a3ce929d0e0e4736"
        );
        assert_eq!(context.tracestate, None);
        assert!(
            TraceContext::parse_headers(&json!({"traceparent": header, "extra": true})).is_err()
        );
        assert!(
            TraceContext::parse_headers(&json!({"traceparent": header, "tracestate": 1})).is_err()
        );
    }
}

#[cfg(test)]
mod guardrail_entry_tests {
    use super::GuardrailChecker;

    #[test]
    fn an_empty_or_blank_entry_names_nothing() {
        let blank = || vec![String::new(), "  \t ".into()];
        let mut built = GuardrailChecker::new(blank(), blank());
        assert_eq!(built.check("echo hello"), None);
        // as a run reads them: not through `new`
        let read = GuardrailChecker {
            denied_commands: blank(),
            blocked_keywords: blank(),
        };
        assert_eq!(read.check("echo hello"), None);
        built.denied_commands.push("rm -rf".into());
        built.blocked_keywords.push("secret".into());
        assert_eq!(built.check("rm  -RF /").unwrap().0, "security_policy");
        assert_eq!(built.check("a Secret").unwrap().0, "content_policy");
        assert_eq!(built.check("echo hello"), None);
    }
}
