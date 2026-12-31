use super::*;
use crate::barrier::ArtifactBarrierConfig;
use crate::data_plane::{BlobTable, ObjectTable};
use crate::permissions::SecretMasker;
use crate::persistence::SqliteWalLogger;
use crate::types::{ChatMessage, CostRateProvenance, ModelUsage, VerificationReport};
use ish_context::ContextStore;
use std::collections::HashMap;
use std::sync::Arc;

/// Turns a run may take when the caller sets no cap and no preset removes it.
pub const DEFAULT_MAX_TURNS: usize = 20;
/// Identical consecutive tool calls (same result) that earn the stuck nudge.
pub const DEFAULT_CIRCUIT_BREAKER_THRESHOLD: usize = crate::stuck::STUCK_THRESHOLD;

/// Facts about the model the loop needs for counting and the reply limit.
/// The core fills them from the model-limits table; the defaults are the
/// unknown-provider fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelLimits {
    pub framing: crate::counting::Framing,
    /// Anthropic requires the reply-limit field (8,192 stands in when unknown).
    pub requires_reply_limit: bool,
    /// Thinking budget a summary call uses (0: thinking off for it).
    pub summary_thinking_budget: usize,
}

impl Default for ModelLimits {
    fn default() -> Self {
        Self {
            framing: crate::counting::Framing::ESTIMATE,
            requires_reply_limit: false,
            summary_thinking_budget: 0,
        }
    }
}

#[derive(Clone)]
pub struct RunnerConfig {
    pub max_turns: usize,
    /// Compaction on the window trigger `T = W - R - M`; default on.
    pub compaction: bool,
    /// Optional fixed ceiling `K` (`compaction_ceiling`): `T = min(W - R - M, K)`.
    pub compaction_ceiling: Option<usize>,
    /// One follow-up asking to check every stated requirement, once per run
    ///; default off.
    pub finish_gate: bool,
    pub model_limits: ModelLimits,
    /// Optional model context limit. When set, runner history is compacted
    /// proactively using observed provider prompt usage and a conservative
    /// serialized-history estimate.
    pub context_window_tokens: Option<usize>,
    /// Optional largest configured completion limit used to reserve reply
    /// capacity before context compaction.
    pub context_max_output_tokens: Option<usize>,
    /// The stuck guard: default on; nudges, never stops the run.
    pub enable_circuit_breaker: bool,
    /// Identical consecutive calls (same tool, arguments and result) that earn the nudge.
    pub circuit_breaker_threshold: usize,
    pub max_cost_usd: Option<f64>,
    /// Estimated USD per million prompt tokens, used for budgets and result accounting.
    pub prompt_cost_per_million_tokens: f64,
    /// Estimated USD per million completion tokens, used for budgets and result accounting.
    pub completion_cost_per_million_tokens: f64,
    /// Whether the configuration this was read from gave both rates; `None` when it was not read
    /// from one. A rate that was not given is a guess, and so is a cost made with it.
    pub rates_given: Option<bool>,
    /// Optional USD per million prompt-cache read tokens for fallback pricing.
    pub cached_prompt_cost_per_million_tokens: Option<f64>,
    /// Optional USD per million prompt-cache write tokens for fallback pricing.
    pub cache_write_cost_per_million_tokens: Option<f64>,
    /// Provenance for the agent-level fallback rates. Monetary budgets require
    /// a fresh card for every rate source that may be selected.
    pub cost_rate_provenance: Option<CostRateProvenance>,
    pub max_total_tokens: Option<usize>,
    pub on_budget_exceeded: String,
    /// The usage scope of the run that delegated this one (`delegation.usage_scope`, an id of
    /// [`crate::usage_scopes`]): a run started off that run's task counts its usage there and is
    /// bounded by its budgets. Unknown, ended or absent: the run's usage is its own.
    pub usage_scope: Option<String>,
    /// This run's position in the delegation chain, resolved from the request's `delegation` and
    /// `max_depth`. Used by a run no other run of this process started on its own task; `None`: a
    /// root run with the default depth limit.
    pub delegation: Option<crate::subagents::DelegationState>,
    /// What the run this one resumes had used when it paused for an approval, and its caps
    /// (`spent`): this run counts on from there, and the original caps bound it too.
    pub spent: Option<ish_data_plane::approvals::RunSpent>,
    pub skip_rust_deref: bool,
    /// Resolve portable `$SOURCE_DATA` references in Rust while leaving opaque
    /// host object/blob handles for the language adapter.
    pub resolve_source_data_in_rust: bool,
    pub blob_table: Option<BlobTable>,
    pub object_table: Option<ObjectTable>,
    pub secret_masker: Option<SecretMasker>,
    pub wal_logger: Option<SqliteWalLogger>,
    /// Optional provider-backed model used for one read-only tool prefetch.
    /// Host model objects remain owned by their language adapter.
    pub speculative_draft_model: Option<Arc<dyn ModelBackend>>,
    /// The `timeout` of the run's model, which the model of a sub-agent or a draft takes when it sets none.
    pub model_timeout: Option<f64>,
    pub speculative_gate: String,
    pub artifact_barrier: Option<ArtifactBarrierConfig>,
    /// Where the files are that the agent's tools change ([`crate::workplace`]).
    pub files: crate::session::SessionFiles,
    pub data_plane_policy: Option<crate::permissions::NativeDataPlanePolicy>,
    pub data_plane_access_control: Option<Arc<dyn crate::permissions::DataPlaneAccessControl>>,
    pub async_data_plane_access_control:
        Option<Arc<dyn crate::permissions::AsyncDataPlaneAccessControl>>,
    /// Run custom host-policy sanitizers over ordinary literal strings in
    /// model-supplied tool arguments. Handle-backed values use their resolver.
    pub sanitize_literal_arguments: bool,
    /// Shared Rust-owned lifecycle callback. Presence disables speculative
    /// read-only batching so hook order matches serial tool execution.
    pub lifecycle_observer: Option<Arc<dyn crate::interceptors::LifecycleObserver>>,
    /// `tool_end` events also carry the whole output a tool stored on disk (`full_result`, up to
    /// 16 MiB), for a consumer that records it. Off by default: the event has the inline result
    /// and `raw_output_path`.
    pub full_tool_results: bool,
    /// The most characters of a result of the caller's own tools the model gets: a longer one is
    /// shown as its first third and last two thirds, and kept whole in the run's archive, which
    /// the archive reader pages through. 0: no limit. A tool's own limit comes first.
    pub max_tool_result_chars: usize,
    /// Warnings the caller's layer raised while it built the run (a tool read-only mode left
    /// out): the run reports them as its first `warning` events and in its result.
    pub startup_warnings: Vec<crate::types::Warning>,
    pub agent_name: String,
    pub max_unfolded_calls: usize,
    pub initial_source_data: HashMap<String, String>,
    /// The compaction archives of a conversation that outlives one run (a session): each run
    /// starts with them in its registers and adds the archives it makes, so a summary in the
    /// history can still be paged through with `read_context_archive` in a later run.
    pub context_archives:
        Option<Arc<parking_lot::Mutex<std::collections::BTreeMap<String, String>>>>,
    pub inherited_source_data: HashMap<String, String>,
    /// Optional shared context destination for accepted tool results. The core
    /// adapter resolves the handle; the engine only receives a cloned store.
    pub context_store: Option<ContextStore>,
    /// Tool names whose results are owned by orchestration rather than shared
    /// as ordinary tool observations (for example subagent dispatch tools).
    pub context_publish_excluded_tools: Vec<String>,
    /// Worker scope captured from the host execution context. Register maps
    /// are initialized and mutated per run, so cached runners remain safe for
    /// concurrent worker invocations.
    pub worker_id: Option<i64>,
    pub guardrails: GuardrailStages,
    /// A member of the run that cannot be read: the run is refused (`invalid_argument`).
    pub request_config_error: Option<String>,
    /// Why the store a run keeps in memory could not be made. No fault of the request: the run is
    /// refused without a code that says so.
    pub local_store_error: Option<String>,
    pub cost_config_error: Option<String>,
    /// JSON Schema for the final assistant response when a host requests a
    /// typed result. The host still materializes the validated JSON value.
    pub structured_output_schema: Option<serde_json::Value>,
    /// Number of repair turns allowed after the initial invalid response.
    pub structured_output_retries: usize,
    pub structured_output_config_error: Option<String>,
    /// Who stores this run's history at its safe points and sends messages into it. For this run
    /// alone: a subagent's run and a speculative draft have none.
    pub safe_points: Option<crate::steering::SharedSafePoints>,
    /// The session's meter, told what this run's context takes. For this run alone, like
    /// `safe_points`.
    pub meter: Option<Arc<crate::session::meter::SessionMeter>>,
}

/// Per-invocation checkpoint controls. `execution_fingerprint` is an opaque
/// host identity for model/tool callback implementations that Rust cannot
/// inspect; Rust combines it with the request, runner configuration, and tool
/// schemas before accepting a resume.
#[derive(Clone, Debug)]
pub struct RunnerCheckpointOptions {
    pub run_id: String,
    pub resume: bool,
    pub execution_fingerprint: String,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RunnerCheckpointStateV1 {
    #[serde(rename = "checkpoint_version")]
    pub(crate) version: u32,
    pub(crate) sequence: u64,
    pub(crate) identity_sha256: String,
    pub(crate) trace_id: String,
    pub(crate) history: Vec<ChatMessage>,
    pub(crate) source_data: HashMap<String, String>,
    pub(crate) next_turn: usize,
    pub(crate) total_tool_calls: usize,
    pub(crate) prompt_tokens: u64,
    pub(crate) completion_tokens: u64,
    #[serde(default)]
    pub(crate) reasoning_tokens: u64,
    pub(crate) model_usages: Vec<ModelUsage>,
    pub(crate) total_cost_usd: f64,
    #[serde(default = "crate::types::default_true")]
    pub(crate) cost_estimate_complete: bool,
    pub(crate) final_content: String,
    pub(crate) call_sig_history: Vec<(String, String)>,
    pub(crate) barrier_retries: usize,
    pub(crate) budget_exit: bool,
    pub(crate) structured_output_retries: usize,
    pub(crate) accumulated_duration_ms: f64,
    pub(crate) completed_result: Option<AgentResult>,
}

pub(crate) fn checkpoint_identity(
    execution_fingerprint: &str,
    system_prompt: Option<&str>,
    user_prompt: &[crate::types::MessagePart],
    history: &[ChatMessage],
    config: &RunnerConfig,
    tools: &HashMap<String, Arc<dyn ToolBackend>>,
) -> String {
    let mut schemas: Vec<_> = tools
        .values()
        .filter(|tool| tool.exposed_to_model() && crate::access::offered(tool))
        .filter_map(|tool| tool.openai_schema_json())
        .collect();
    schemas.sort_by(|a, b| {
        a.pointer("/function/name")
            .and_then(serde_json::Value::as_str)
            .cmp(
                &b.pointer("/function/name")
                    .and_then(serde_json::Value::as_str),
            )
    });
    let user_prompt = match user_prompt {
        [] => serde_json::json!(""),
        [crate::types::MessagePart::Text { text }] => serde_json::json!(text),
        parts => serde_json::json!(parts),
    };
    let value = serde_json::json!({
        "execution_fingerprint": execution_fingerprint,
        "system_prompt": system_prompt, "user_prompt": user_prompt, "history": history,
        "tool_schemas": schemas, "max_turns": config.max_turns, "max_cost_usd": config.max_cost_usd,
        "max_total_tokens": config.max_total_tokens, "on_budget_exceeded": config.on_budget_exceeded,
        "agent_name": config.agent_name, "compaction": config.compaction,
        "compaction_ceiling": config.compaction_ceiling, "finish_gate": config.finish_gate,
        "context_window_tokens": config.context_window_tokens,
        "context_max_output_tokens": config.context_max_output_tokens,
        "structured_output_schema": config.structured_output_schema,
        "structured_output_retries": config.structured_output_retries, "guardrails": config.guardrails,
        "artifact_barrier": config.artifact_barrier.as_ref().map(|barrier| serde_json::json!({"enabled": barrier.enabled, "max_retries": barrier.max_retries})),
        "initial_source_data": config.initial_source_data, "inherited_source_data": config.inherited_source_data,
        "worker_id": config.worker_id, "skip_rust_deref": config.skip_rust_deref,
        "resolve_source_data_in_rust": config.resolve_source_data_in_rust,
        "sanitize_literal_arguments": config.sanitize_literal_arguments,
    });
    let bytes = ish_data_plane::canonical_json::to_vec(&value).unwrap_or_default();
    crate::crypto::hash_sha256(&bytes)
}

pub struct RunnerCheckpointRequest {
    pub(crate) options: RunnerCheckpointOptions,
    pub(crate) identity_sha256: String,
}

pub(crate) struct RunnerCheckpointRuntime {
    pub(crate) logger: SqliteWalLogger,
    pub(crate) run_id: String,
    pub(crate) record: Option<crate::persistence::RunnerCheckpointRecord>,
    pub(crate) state: RunnerCheckpointStateV1,
}

impl RunnerCheckpointRuntime {
    pub(crate) async fn save(
        &mut self,
        status: crate::persistence::RunnerCheckpointStatus,
    ) -> Result<(), crate::errors::RunnerCheckpointError> {
        let failed = |error: String| {
            crate::errors::RunnerCheckpointError::Execution(format!(
                "RunnerCheckpointError: {error}"
            ))
        };
        let state_json =
            serde_json::to_string(&self.state).map_err(|error| failed(error.to_string()))?;
        let logger = self.logger.clone();
        let run_id = self.run_id.clone();
        let sequence = self.state.sequence;
        let updated_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let expected_revision = self.record.as_ref().map(|record| record.revision);
        let record = run_sqlite_blocking("write runner checkpoint", move || {
            logger.save_runner_checkpoint(
                &run_id,
                expected_revision,
                sequence,
                status,
                &state_json,
                updated_at,
            )
        })
        .await
        .map_err(|error| failed(error.to_string()))?;
        self.record = Some(record);
        Ok(())
    }
}

/// Run synchronous SQLite work away from Tokio's async executor threads.
pub(crate) async fn run_sqlite_blocking<T, F>(operation: &'static str, work: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| format!("SQLite task failed while trying to {operation}: {error}"))?
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub struct GuardrailStages {
    /// Checks user input before the first model request.
    pub input: Vec<crate::interceptors::GuardrailChecker>,
    /// Checks normalized tool arguments before backend dispatch.
    pub tool_input: Vec<crate::interceptors::GuardrailChecker>,
    /// Checks tool results before they enter model history or source registers.
    pub tool_output: Vec<crate::interceptors::GuardrailChecker>,
    /// Checks every assistant text response before it is emitted or executed.
    pub output: Vec<crate::interceptors::GuardrailChecker>,
}

impl GuardrailStages {
    fn normalize(&mut self) {
        self.input
            .iter_mut()
            .chain(self.tool_input.iter_mut())
            .chain(self.tool_output.iter_mut())
            .chain(self.output.iter_mut())
            .for_each(crate::interceptors::GuardrailChecker::normalize);
    }

    pub(crate) fn check_typed(
        &self,
        stage: &str,
        text: &str,
    ) -> Result<(), GuardrailViolationDetails> {
        let checkers = match stage {
            "input" => &self.input,
            "tool_input" => &self.tool_input,
            "tool_output" => &self.tool_output,
            "output" => &self.output,
            _ => return Ok(()),
        };
        match crate::interceptors::check_guardrail_checkers(checkers, stage, text) {
            Some((stage, violation_type, message)) => Err(GuardrailViolationDetails {
                stage,
                violation_type,
                message,
            }),
            None => Ok(()),
        }
    }
}

/// Extract validated JSON text so native adapters can decode it into host types.
pub fn extract_structured_json(content: &str) -> Result<&str, String> {
    structured_json_candidate(content).map(|(candidate, _)| candidate)
}

pub fn parse_structured_json(content: &str) -> Result<serde_json::Value, String> {
    structured_json_candidate(content).map(|(_, value)| value)
}

fn structured_json_candidate(content: &str) -> Result<(&str, serde_json::Value), String> {
    let trimmed = content.trim();
    if let Ok(value) = serde_json::from_str(trimmed) {
        return Ok((trimmed, value));
    }
    if let Some(fence_start) = trimmed.find("```") {
        let after_fence = &trimmed[fence_start + 3..];
        if let Some(fence_end) = after_fence.find("```") {
            let body = after_fence[..fence_end].trim();
            let candidate = body.strip_prefix("json").unwrap_or(body).trim();
            if let Ok(value) = serde_json::from_str(candidate) {
                return Ok((candidate, value));
            }
            if let Some((_, body)) = body.split_once('\n') {
                let candidate = body.trim();
                if let Ok(value) = serde_json::from_str(candidate) {
                    return Ok((candidate, value));
                }
            }
        }
    }
    let starts = [trimmed.find('{'), trimmed.find('[')]
        .into_iter()
        .flatten()
        .min();
    let ends = [trimmed.rfind('}'), trimmed.rfind(']')]
        .into_iter()
        .flatten()
        .max();
    match (starts, ends) {
        (Some(start), Some(end)) if start <= end => {
            let candidate = &trimmed[start..=end];
            serde_json::from_str(candidate)
                .map(|value| (candidate, value))
                .map_err(|error| format!("response is not valid JSON: {error}"))
        }
        _ => Err("response does not contain a JSON object or array".to_string()),
    }
}

pub(crate) async fn verification_report(
    config: &RunnerConfig,
    content: &str,
    budget_exit: bool,
    on_event: &mut Option<&mut (dyn FnMut(crate::types::StreamEvent) + Send)>,
    warnings: &mut Vec<crate::types::Warning>,
) -> VerificationReport {
    let structured_output_configured = config.structured_output_schema.is_some();
    let structured_output_validated = if budget_exit {
        false
    } else if let Some(schema) = config.structured_output_schema.as_ref() {
        parse_structured_json(content)
            .map(|value| validate_structured_schema(&value, schema).is_empty())
            .unwrap_or(false)
    } else {
        false
    };
    let expected_artifacts = config
        .artifact_barrier
        .as_ref()
        .filter(|barrier| barrier.enabled)
        .map(|barrier| barrier.expected_artifacts.clone())
        .unwrap_or_default();
    let checked = match &config.artifact_barrier {
        Some(barrier) => barrier.find_missing().await,
        None => Ok(Vec::new()),
    };
    let unchecked = checked.is_err();
    let missing_artifacts = checked.unwrap_or_else(|why| {
        let message = format!("the expected artifacts could not be checked: {why}");
        crate::turn_loop::emit_warning(
            on_event,
            warnings,
            crate::types::Warning::new("artifacts_not_checked".to_string(), message),
        );
        Vec::new()
    });
    let configured = structured_output_configured || !expected_artifacts.is_empty();
    VerificationReport {
        status: if !configured {
            "not_configured".to_string()
        } else if structured_output_configured && !structured_output_validated
            || unchecked
            || !missing_artifacts.is_empty()
        {
            "incomplete".to_string()
        } else {
            "passed".to_string()
        },
        structured_output_configured,
        structured_output_validated,
        expected_artifacts,
        missing_artifacts,
    }
}

/// A keyword that only annotates a schema, as the generators of schemas write them: it constrains no
/// reply, so it is let through. Every other keyword the check of a reply does not read is refused, for
/// what it asked for would not be checked.
fn is_annotation(keyword: &str) -> bool {
    keyword.starts_with("x-")
        || matches!(
            keyword,
            "$comment" | "contentEncoding" | "contentMediaType" | "discriminator"
        )
}

/// A whole number that is not negative, written as `5` or as `5.0`.
fn whole_number(value: &serde_json::Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        value
            .as_f64()
            .filter(|number| {
                number.fract() == 0.0 && (0.0..=9_007_199_254_740_992.0).contains(number)
            })
            .map(|number| number as u64)
    })
}

fn validate_structured_schema_definition(schema: &serde_json::Value) -> Result<(), String> {
    const SUPPORTED: &[&str] = &[
        "$schema",
        "$id",
        "$defs",
        "definitions",
        "$ref",
        "title",
        "description",
        "default",
        "examples",
        "deprecated",
        "readOnly",
        "writeOnly",
        "type",
        "enum",
        "const",
        "allOf",
        "anyOf",
        "oneOf",
        "properties",
        "patternProperties",
        "required",
        "additionalProperties",
        "items",
        "additionalItems",
        "minItems",
        "maxItems",
        "uniqueItems",
        "minProperties",
        "maxProperties",
        "minLength",
        "maxLength",
        "pattern",
        "format",
        "minimum",
        "maximum",
        "exclusiveMinimum",
        "exclusiveMaximum",
        "multipleOf",
    ];

    type Fits = fn(&serde_json::Value) -> bool;
    fn schema_node(value: &serde_json::Value) -> bool {
        value.is_object() || value.is_boolean()
    }
    // A keyword whose value cannot be read would constrain nothing.
    const KEYWORD_VALUES: &[(&[&str], &str, Fits)] = &[
        (&["$ref"], "a string", serde_json::Value::is_string),
        (
            &["$defs", "definitions", "properties", "patternProperties"],
            "an object",
            serde_json::Value::is_object,
        ),
        (&["required"], "an array of strings", |value| {
            value
                .as_array()
                .is_some_and(|items| items.iter().all(serde_json::Value::is_string))
        }),
        (
            &["enum", "allOf", "anyOf", "oneOf"],
            "an array",
            serde_json::Value::is_array,
        ),
        (&["items"], "a schema or an array of schemas", |value| {
            schema_node(value) || value.is_array()
        }),
        (
            &["additionalItems", "additionalProperties"],
            "a schema",
            schema_node,
        ),
        (
            &[
                "minItems",
                "maxItems",
                "minProperties",
                "maxProperties",
                "minLength",
                "maxLength",
            ],
            "a non-negative integer",
            |value| whole_number(value).is_some(),
        ),
        (
            &["minimum", "maximum", "multipleOf"],
            "a number",
            serde_json::Value::is_number,
        ),
        // A boolean is the draft-4 form, which says whether `minimum` or `maximum` is exclusive.
        (
            &["exclusiveMinimum", "exclusiveMaximum"],
            "a number or a boolean",
            |value| value.is_number() || value.is_boolean(),
        ),
        (&["uniqueItems"], "a boolean", serde_json::Value::is_boolean),
    ];

    fn visit(
        schema: &serde_json::Value,
        root: &serde_json::Value,
        visited_refs: &mut std::collections::HashSet<String>,
        depth: usize,
    ) -> Result<(), String> {
        if depth > 64 {
            return Err("schema reference depth exceeds 64".to_string());
        }
        let Some(object) = schema.as_object() else {
            return if schema.is_boolean() {
                Ok(())
            } else {
                Err("schema nodes must be objects or booleans".to_string())
            };
        };
        if let Some(keyword) = object
            .keys()
            .find(|key| !SUPPORTED.contains(&key.as_str()) && !is_annotation(key))
        {
            return Err(format!("unsupported JSON Schema constraint '{keyword}'"));
        }
        if object.contains_key("format")
            && !object
                .get("format")
                .is_some_and(serde_json::Value::is_string)
        {
            return Err("JSON Schema format must be a string".to_string());
        }
        if let Some(format) = object.get("format").and_then(serde_json::Value::as_str) {
            if ![
                "email",
                "uri",
                "url",
                "date-time",
                "date",
                "time",
                "uuid",
                "ipv4",
                "ipv6",
            ]
            .contains(&format)
            {
                return Err(format!("unsupported JSON Schema format '{format}'"));
            }
        }
        if let Some(type_value) = object.get("type") {
            let known_type = |value: &serde_json::Value| {
                value.as_str().is_some_and(|name| {
                    [
                        "object", "array", "string", "integer", "number", "boolean", "null",
                    ]
                    .contains(&name)
                })
            };
            if !(known_type(type_value)
                || type_value
                    .as_array()
                    .is_some_and(|types| types.iter().all(known_type)))
            {
                return Err("unsupported or malformed JSON Schema type".to_string());
            }
        }
        if object.contains_key("pattern") {
            let Some(pattern) = object.get("pattern").and_then(serde_json::Value::as_str) else {
                return Err("JSON Schema pattern must be a string".to_string());
            };
            regex::Regex::new(pattern)
                .map_err(|error| format!("invalid JSON Schema pattern: {error}"))?;
        }
        for (keywords, wanted, fits) in KEYWORD_VALUES {
            for keyword in *keywords {
                if object.get(*keyword).is_some_and(|value| !fits(value)) {
                    return Err(format!("JSON Schema {keyword} must be {wanted}"));
                }
            }
        }
        if let Some(reference) = object.get("$ref").and_then(serde_json::Value::as_str) {
            if visited_refs.insert(reference.to_string()) {
                let Some(target) = reference
                    .strip_prefix('#')
                    .and_then(|pointer| root.pointer(pointer))
                else {
                    return Err(format!("unresolved JSON Schema reference '{reference}'"));
                };
                visit(target, root, visited_refs, depth + 1)?;
            }
        }
        for keyword in ["$defs", "definitions", "properties", "patternProperties"] {
            if let Some(children) = object.get(keyword).and_then(serde_json::Value::as_object) {
                for (name, child) in children {
                    if keyword == "patternProperties" {
                        regex::Regex::new(name).map_err(|error| {
                            format!("invalid patternProperties expression '{name}': {error}")
                        })?;
                    }
                    visit(child, root, visited_refs, depth + 1)?;
                }
            }
        }
        for keyword in ["items", "additionalItems", "additionalProperties"] {
            if let Some(child) = object.get(keyword) {
                if let Some(items) = child.as_array() {
                    for item in items {
                        visit(item, root, visited_refs, depth + 1)?;
                    }
                } else if child.is_object() || child.is_boolean() {
                    visit(child, root, visited_refs, depth + 1)?;
                }
            }
        }
        for keyword in ["allOf", "anyOf", "oneOf"] {
            if let Some(branches) = object.get(keyword).and_then(serde_json::Value::as_array) {
                for branch in branches {
                    visit(branch, root, visited_refs, depth + 1)?;
                }
            }
        }
        Ok(())
    }

    visit(schema, schema, &mut std::collections::HashSet::new(), 0)?;
    refuse_reference_cycles(schema)
}

/// The most `$ref`, `allOf`, `anyOf` and `oneOf` in a row that a reply is checked through: none of them
/// takes a step into the value, and the check of a reply ends after this many steps.
const MAX_SCHEMA_STEPS: usize = 64;

/// The most checks of a reply that are open at once, over all the levels of the value: each is a frame of
/// the stack.
const MAX_CHECK_NESTING: usize = 512;

/// How deep a check of a reply is.
#[derive(Clone, Copy, Default)]
struct Depth {
    /// `$ref`, `allOf`, `anyOf` and `oneOf` followed since the last step into the value.
    steps: usize,
    /// All the checks that are open.
    nesting: usize,
}

impl Depth {
    /// Of a check of the same value.
    fn in_place(self) -> Self {
        Self {
            steps: self.steps + 1,
            nesting: self.nesting + 1,
        }
    }

    /// Of a check of a member or an item of the value.
    fn into_value(self) -> Self {
        Self {
            steps: 0,
            nesting: self.nesting + 1,
        }
    }
}

/// The nodes `node` leads to without a step into the value.
fn in_place<'a>(
    node: &'a serde_json::Value,
    root: &'a serde_json::Value,
) -> impl Iterator<Item = &'a serde_json::Value> {
    let reference = node.get("$ref").and_then(serde_json::Value::as_str);
    let target = reference
        .and_then(|reference| reference.strip_prefix('#'))
        .and_then(|pointer| root.pointer(pointer));
    let branches = ["allOf", "anyOf", "oneOf"]
        .into_iter()
        .filter_map(|keyword| node.get(keyword)?.as_array())
        .flatten();
    target.into_iter().chain(branches)
}

/// Refuses a `$ref` that leads back to where it started through `$ref`, `allOf`, `anyOf` and `oneOf`
/// alone, whose validation would not end, and a chain of more than [`MAX_SCHEMA_STEPS`] of them,
/// which no reply could be checked against. A chain is followed without recursion, however long.
fn refuse_reference_cycles(root: &serde_json::Value) -> Result<(), String> {
    // the longest chain from each node that was followed to its end
    let mut longest = std::collections::HashMap::new();
    // every node, since any of them may be where a cycle or a chain begins
    let mut nodes = vec![root];
    while let Some(node) = nodes.pop() {
        match node {
            serde_json::Value::Object(members) => nodes.extend(members.values()),
            serde_json::Value::Array(items) => nodes.extend(items),
            _ => {}
        }
        if longest.contains_key(&std::ptr::from_ref(node)) {
            continue;
        }
        let mut open = std::collections::HashSet::from([std::ptr::from_ref(node)]);
        // each with what is left to follow from it and the longest chain found so far
        let mut chain = vec![(node, in_place(node, root).peekable(), 0)];
        while let Some((node, left, found)) = chain.last_mut() {
            let Some(&next) = left.peek() else {
                let (node, steps) = (std::ptr::from_ref(*node), *found);
                if steps > MAX_SCHEMA_STEPS {
                    return Err(format!(
                        "a JSON Schema may follow at most {MAX_SCHEMA_STEPS} '$ref', 'allOf', 'anyOf' \
                         and 'oneOf' in a row"
                    ));
                }
                open.remove(&node);
                longest.insert(node, steps);
                chain.pop();
                continue;
            };
            if let Some(steps) = longest.get(&std::ptr::from_ref(next)) {
                *found = (*found).max(steps + 1);
                left.next();
            } else if open.insert(std::ptr::from_ref(next)) {
                // it stays the next one, and is counted once it was followed
                chain.push((next, in_place(next, root).peekable(), 0));
            } else {
                return Err(
                    "a JSON Schema $ref cycle must pass through a keyword such as 'properties' or 'items'"
                        .to_string(),
                );
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_structured_schema(
    value: &serde_json::Value,
    schema: &serde_json::Value,
) -> Vec<String> {
    /// What was found for a schema node and a place of the value; `None` while it is being looked for.
    type Checked = std::collections::HashMap<
        (*const serde_json::Value, *const serde_json::Value),
        Option<Vec<String>>,
    >;

    // Once for each pair: branches that refer to the same schema would otherwise double the work at
    // every level.
    fn check(
        value: &serde_json::Value,
        schema: &serde_json::Value,
        root: &serde_json::Value,
        path: &str,
        depth: Depth,
        checked: &mut Checked,
    ) -> Vec<String> {
        let pair = (std::ptr::from_ref(schema), std::ptr::from_ref(value));
        match checked.get(&pair) {
            Some(Some(errors)) => return errors.clone(),
            Some(None) => return vec![format!("{path}: the schema refers to itself")],
            None => {}
        }
        checked.insert(pair, None);
        let errors = check_node(value, schema, root, path, depth, checked);
        checked.insert(pair, Some(errors.clone()));
        errors
    }

    fn check_node(
        value: &serde_json::Value,
        schema: &serde_json::Value,
        root: &serde_json::Value,
        path: &str,
        depth: Depth,
        checked: &mut Checked,
    ) -> Vec<String> {
        if depth.steps > MAX_SCHEMA_STEPS {
            return vec![format!("{path}: schema reference depth exceeded")];
        }
        if depth.nesting > MAX_CHECK_NESTING {
            return vec![format!("{path}: value nests too deeply for its schema")];
        }
        if schema == true {
            return Vec::new();
        }
        if schema == false {
            return vec![format!("{path}: value is not allowed")];
        }
        let Some(object) = schema.as_object() else {
            return vec![format!("{path}: invalid schema node")];
        };
        if let Some(keyword) = object.keys().find(|keyword| {
            ![
                "$schema",
                "$id",
                "$defs",
                "definitions",
                "$ref",
                "title",
                "description",
                "default",
                "examples",
                "deprecated",
                "readOnly",
                "writeOnly",
                "type",
                "enum",
                "const",
                "allOf",
                "anyOf",
                "oneOf",
                "properties",
                "patternProperties",
                "required",
                "additionalProperties",
                "items",
                "additionalItems",
                "minItems",
                "maxItems",
                "uniqueItems",
                "minProperties",
                "maxProperties",
                "minLength",
                "maxLength",
                "pattern",
                "format",
                "minimum",
                "maximum",
                "exclusiveMinimum",
                "exclusiveMaximum",
                "multipleOf",
            ]
            .contains(&keyword.as_str())
                && !is_annotation(keyword)
        }) {
            return vec![format!(
                "{path}: unsupported JSON Schema constraint '{keyword}'"
            )];
        }

        let mut errors = Vec::new();
        if let Some(reference) = object.get("$ref").and_then(serde_json::Value::as_str) {
            let Some(target) = reference
                .strip_prefix('#')
                .and_then(|pointer| root.pointer(pointer))
            else {
                return vec![format!("{path}: unresolved schema reference '{reference}'")];
            };
            errors.extend(check(value, target, root, path, depth.in_place(), checked));
        }

        for keyword in ["allOf", "anyOf", "oneOf"] {
            if let Some(branches) = object.get(keyword).and_then(serde_json::Value::as_array) {
                let outcomes: Vec<Vec<String>> = branches
                    .iter()
                    .map(|branch| check(value, branch, root, path, depth.in_place(), checked))
                    .collect();
                let matching = outcomes.iter().filter(|errors| errors.is_empty()).count();
                let valid = match keyword {
                    "allOf" => matching == outcomes.len(),
                    "anyOf" => matching > 0,
                    _ => matching == 1,
                };
                if !valid {
                    return vec![format!("{path}: value does not satisfy {keyword}")];
                }
            }
        }

        if let Some(expected) = object.get("type") {
            let matches = |type_name: &str| match type_name {
                "object" => value.is_object(),
                "array" => value.is_array(),
                "string" => value.is_string(),
                "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
                "number" => value.is_number(),
                "boolean" => value.is_boolean(),
                "null" => value.is_null(),
                _ => true,
            };
            let matches_expected = expected
                .as_str()
                .map(matches)
                .or_else(|| {
                    expected.as_array().map(|types| {
                        types
                            .iter()
                            .filter_map(serde_json::Value::as_str)
                            .any(matches)
                    })
                })
                .unwrap_or(true);
            if !matches_expected {
                return vec![format!("{path}: value has the wrong JSON type")];
            }
        }
        if object
            .get("enum")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|values| !values.contains(value))
        {
            return vec![format!("{path}: value is not in the allowed enum")];
        }
        if object
            .get("const")
            .is_some_and(|expected| expected != value)
        {
            return vec![format!(
                "{path}: value does not match the required constant"
            )];
        }

        if let Some(properties) = value.as_object() {
            if let Some(required) = object.get("required").and_then(serde_json::Value::as_array) {
                for key in required.iter().filter_map(serde_json::Value::as_str) {
                    if !properties.contains_key(key) {
                        errors.push(format!("{path}.{key}: required property is missing"));
                    }
                }
            }
            let declared = object
                .get("properties")
                .and_then(serde_json::Value::as_object);
            if let Some(declared) = declared {
                for (key, child) in declared {
                    if let Some(child_value) = properties.get(key) {
                        errors.extend(check(
                            child_value,
                            child,
                            root,
                            &format!("{path}.{key}"),
                            depth.into_value(),
                            checked,
                        ));
                    }
                }
            }
            // Each expression is compiled once, for the keys it matches and for those it leaves over.
            let mut patterns = Vec::new();
            if let Some(pattern_properties) = object
                .get("patternProperties")
                .and_then(serde_json::Value::as_object)
            {
                for (pattern, child_schema) in pattern_properties {
                    match regex::Regex::new(pattern) {
                        Ok(regex) => patterns.push((regex, child_schema)),
                        Err(error) => errors.push(format!(
                            "{path}: invalid patternProperties expression '{pattern}': {error}"
                        )),
                    }
                }
            }
            for (regex, child_schema) in &patterns {
                for (key, child_value) in properties {
                    if regex.is_match(key) {
                        errors.extend(check(
                            child_value,
                            child_schema,
                            root,
                            &format!("{path}.{key}"),
                            depth.into_value(),
                            checked,
                        ));
                    }
                }
            }
            // `additionalProperties` speaks for the keys that neither of the two above names.
            let additional = properties.iter().filter(|(key, _)| {
                !declared.is_some_and(|declared| declared.contains_key(*key))
                    && !patterns.iter().any(|(regex, _)| regex.is_match(key))
            });
            match object.get("additionalProperties") {
                Some(serde_json::Value::Bool(false)) => {
                    for (key, _) in additional {
                        errors.push(format!("{path}.{key}: additional property is not allowed"));
                    }
                }
                Some(extra_schema @ serde_json::Value::Object(_)) => {
                    for (key, child_value) in additional {
                        errors.extend(check(
                            child_value,
                            extra_schema,
                            root,
                            &format!("{path}.{key}"),
                            depth.into_value(),
                            checked,
                        ));
                    }
                }
                _ => {}
            }
            if object
                .get("minProperties")
                .and_then(whole_number)
                .is_some_and(|min| properties.len() < min as usize)
            {
                errors.push(format!("{path}: object has fewer than minProperties"));
            }
            if object
                .get("maxProperties")
                .and_then(whole_number)
                .is_some_and(|max| properties.len() > max as usize)
            {
                errors.push(format!("{path}: object has more than maxProperties"));
            }
        }
        if let Some(items) = value.as_array() {
            if let Some(min) = object.get("minItems").and_then(whole_number) {
                if items.len() < min as usize {
                    errors.push(format!("{path}: array has fewer than minItems"));
                }
            }
            if let Some(max) = object.get("maxItems").and_then(whole_number) {
                if items.len() > max as usize {
                    errors.push(format!("{path}: array has more than maxItems"));
                }
            }
            if object.get("uniqueItems") == Some(&serde_json::Value::Bool(true)) {
                for (index, item) in items.iter().enumerate() {
                    if items[..index].contains(item) {
                        errors.push(format!("{path}[{index}]: array item is not unique"));
                        break;
                    }
                }
            }
            if let Some(item_schema) = object.get("items") {
                if let Some(tuple_schemas) = item_schema.as_array() {
                    for (index, (item, item_schema)) in items.iter().zip(tuple_schemas).enumerate()
                    {
                        errors.extend(check(
                            item,
                            item_schema,
                            root,
                            &format!("{path}[{index}]"),
                            depth.into_value(),
                            checked,
                        ));
                    }
                    if items.len() > tuple_schemas.len() {
                        match object.get("additionalItems") {
                            Some(serde_json::Value::Bool(false)) => {
                                errors
                                    .push(format!("{path}: array has disallowed additional items"));
                            }
                            Some(additional_schema)
                                if additional_schema.is_object()
                                    || additional_schema.is_boolean() =>
                            {
                                for (index, item) in
                                    items.iter().enumerate().skip(tuple_schemas.len())
                                {
                                    errors.extend(check(
                                        item,
                                        additional_schema,
                                        root,
                                        &format!("{path}[{index}]"),
                                        depth.into_value(),
                                        checked,
                                    ));
                                }
                            }
                            _ => {}
                        }
                    }
                } else {
                    for (index, item) in items.iter().enumerate() {
                        errors.extend(check(
                            item,
                            item_schema,
                            root,
                            &format!("{path}[{index}]"),
                            depth.into_value(),
                            checked,
                        ));
                    }
                }
            }
        }
        if let Some(text) = value.as_str() {
            let length = text.chars().count() as u64;
            if object
                .get("minLength")
                .and_then(whole_number)
                .is_some_and(|min| length < min)
            {
                errors.push(format!("{path}: string is shorter than minLength"));
            }
            if object
                .get("maxLength")
                .and_then(whole_number)
                .is_some_and(|max| length > max)
            {
                errors.push(format!("{path}: string is longer than maxLength"));
            }
            if let Some(pattern) = object.get("pattern").and_then(serde_json::Value::as_str) {
                match regex::Regex::new(pattern) {
                    Ok(regex) if !regex.is_match(text) => {
                        errors.push(format!("{path}: string does not match pattern"));
                    }
                    Err(error) => errors.push(format!("{path}: invalid schema pattern: {error}")),
                    _ => {}
                }
            }
            if let Some(format) = object.get("format").and_then(serde_json::Value::as_str) {
                let valid = match format {
                    "email" => regex::Regex::new(r"^[^@\s]+@[^@\s]+\.[^@\s]+$")
                        .is_ok_and(|regex| regex.is_match(text)),
                    "uri" | "url" => regex::Regex::new(r"^[A-Za-z][A-Za-z0-9+.-]*:")
                        .is_ok_and(|regex| regex.is_match(text)),
                    "date-time" => chrono::DateTime::parse_from_rfc3339(text).is_ok(),
                    "date" => chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").is_ok(),
                    "time" => {
                        chrono::NaiveTime::parse_from_str(text, "%H:%M:%S%.f").is_ok()
                            || chrono::NaiveTime::parse_from_str(text, "%H:%M:%S").is_ok()
                    }
                    "uuid" => uuid::Uuid::parse_str(text).is_ok(),
                    "ipv4" => text.parse::<std::net::Ipv4Addr>().is_ok(),
                    "ipv6" => text.parse::<std::net::Ipv6Addr>().is_ok(),
                    _ => return vec![format!("{path}: unsupported JSON Schema format '{format}'")],
                };
                if !valid {
                    errors.push(format!("{path}: string does not match format '{format}'"));
                }
            }
        }
        if let Some(number) = value.as_f64() {
            let exclusive = |keyword| object.get(keyword) == Some(&serde_json::Value::Bool(true));
            if object
                .get("minimum")
                .and_then(serde_json::Value::as_f64)
                .is_some_and(|bound| {
                    number < bound || (number == bound && exclusive("exclusiveMinimum"))
                })
            {
                errors.push(format!("{path}: value violates minimum"));
            }
            if object
                .get("maximum")
                .and_then(serde_json::Value::as_f64)
                .is_some_and(|bound| {
                    number > bound || (number == bound && exclusive("exclusiveMaximum"))
                })
            {
                errors.push(format!("{path}: value violates maximum"));
            }
            for keyword in ["exclusiveMinimum", "exclusiveMaximum"] {
                if object
                    .get(keyword)
                    .and_then(serde_json::Value::as_f64)
                    .is_some_and(|bound| {
                        if keyword == "exclusiveMinimum" {
                            number <= bound
                        } else {
                            number >= bound
                        }
                    })
                {
                    errors.push(format!("{path}: value violates {keyword}"));
                }
            }
            if let Some(divisor) = object.get("multipleOf").and_then(serde_json::Value::as_f64) {
                if divisor <= 0.0 || ((number / divisor) - (number / divisor).round()).abs() > 1e-9
                {
                    errors.push(format!("{path}: value violates multipleOf"));
                }
            }
        }
        errors
    }

    check(
        value,
        schema,
        schema,
        "$",
        Depth::default(),
        &mut Checked::new(),
    )
}

impl Default for RunnerConfig {
    fn default() -> Self {
        Self {
            max_turns: DEFAULT_MAX_TURNS,
            compaction: true,
            compaction_ceiling: None,
            finish_gate: false,
            model_limits: ModelLimits::default(),
            context_window_tokens: None,
            context_max_output_tokens: None,
            enable_circuit_breaker: true,
            circuit_breaker_threshold: DEFAULT_CIRCUIT_BREAKER_THRESHOLD,
            max_cost_usd: None,
            prompt_cost_per_million_tokens: 5.0,
            completion_cost_per_million_tokens: 15.0,
            rates_given: None,
            cached_prompt_cost_per_million_tokens: None,
            cache_write_cost_per_million_tokens: None,
            cost_rate_provenance: None,
            max_total_tokens: None,
            on_budget_exceeded: "summarize_and_exit".to_string(),
            usage_scope: None,
            delegation: None,
            spent: None,
            skip_rust_deref: false,
            resolve_source_data_in_rust: false,
            blob_table: None,
            object_table: None,
            secret_masker: None,
            wal_logger: None,
            speculative_draft_model: None,
            model_timeout: None,
            speculative_gate: "read_only".to_string(),
            artifact_barrier: None,
            files: Default::default(),
            data_plane_policy: None,
            data_plane_access_control: None,
            async_data_plane_access_control: None,
            sanitize_literal_arguments: false,
            lifecycle_observer: None,
            startup_warnings: Vec::new(),
            agent_name: "agent".to_string(),
            max_unfolded_calls: 32,
            initial_source_data: HashMap::new(),
            context_archives: None,
            full_tool_results: false,
            max_tool_result_chars: ish_caps::output_cap::OUTPUT_INLINE_LIMIT,
            inherited_source_data: HashMap::new(),
            context_store: None,
            context_publish_excluded_tools: Vec::new(),
            worker_id: None,
            guardrails: GuardrailStages::default(),
            request_config_error: None,
            local_store_error: None,
            cost_config_error: None,
            structured_output_schema: None,
            structured_output_retries: 1,
            structured_output_config_error: None,
            safe_points: None,
            meter: None,
        }
    }
}

/// The store made for a run that keeps its records in memory, or why there is none.
fn local_store<S>(
    made: Result<S, impl std::fmt::Display>,
    error: &mut Option<String>,
) -> Option<S> {
    made.map_err(|cause| {
        *error = Some(format!(
            "Could not create local in-memory persistence: {cause}"
        ));
    })
    .ok()
}

impl RunnerConfig {
    /// The refusal of a run for a member of its request that could not be read, as far as no model is
    /// needed to know it.
    pub fn refused_members(&self) -> Result<(), crate::CoreRunnerError> {
        if let Some(error) = self.request_config_error.as_deref() {
            return Err(crate::CoreRunnerError::RequestConfiguration(
                error.to_string(),
            ));
        }
        if let Some(error) = self.cost_validation_error() {
            return Err(crate::CoreRunnerError::CostConfiguration(error.clone()));
        }
        if let Some(error) = self.local_store_error.as_deref() {
            return Err(crate::CoreRunnerError::Other(error.to_string()));
        }
        Ok(())
    }

    /// The refusal of a run for a `structured_output_schema` no reply could be checked against.
    pub fn refused_output_schema(&self) -> Result<(), crate::CoreRunnerError> {
        match self.structured_output_config_error.as_deref() {
            Some(error) => Err(crate::CoreRunnerError::StructuredOutputConfiguration(
                error.to_string(),
            )),
            None => Ok(()),
        }
    }

    pub(crate) fn cost_validation_error(&self) -> Option<String> {
        if let Some(error) = &self.cost_config_error {
            return Some(error.clone());
        }
        for (field, value) in [
            ("max_cost_usd", self.max_cost_usd),
            (
                "prompt_cost_per_million_tokens",
                Some(self.prompt_cost_per_million_tokens),
            ),
            (
                "completion_cost_per_million_tokens",
                Some(self.completion_cost_per_million_tokens),
            ),
            (
                "cached_prompt_cost_per_million_tokens",
                self.cached_prompt_cost_per_million_tokens,
            ),
            (
                "cache_write_cost_per_million_tokens",
                self.cache_write_cost_per_million_tokens,
            ),
        ] {
            if value.is_some_and(|number| !number.is_finite() || number < 0.0) {
                return Some(format!("{field} must be a finite non-negative number"));
            }
        }
        None
    }

    pub(crate) fn cost_budget_provenance_error(&self, model: &dyn ModelBackend) -> Option<String> {
        let limit = self.max_cost_usd?;
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs_f64())
            .unwrap_or(f64::INFINITY);
        let requirements = model.cost_rate_requirements();
        let requirements = if requirements.is_empty() {
            vec![CostRateRequirement::AgentFallback]
        } else {
            requirements
        };
        for requirement in requirements {
            let provenance = match requirement {
                CostRateRequirement::AgentFallback => self.cost_rate_provenance.clone(),
                CostRateRequirement::ProviderSpecific(provenance) => provenance,
            };
            let Some(provenance) = provenance.as_ref() else {
                return Some(format!(
                    "max_cost_usd={limit} requires cost_rate_provenance for every selectable model price"
                ));
            };
            if let Err(error) = provenance.validate(now_unix) {
                return Some(format!(
                    "max_cost_usd={limit} cannot use stale or invalid pricing: {error}"
                ));
            }
        }
        None
    }

    /// A resumed run keeps the caps of the run it resumes: the lower of each pair applies.
    pub(crate) fn keep_original_caps(&mut self) {
        let Some(spent) = &self.spent else { return };
        let limit = |cap: Option<u64>| cap.and_then(|cap| usize::try_from(cap).ok());
        if let Some(cap) = limit(spent.max_turns) {
            self.max_turns = self.max_turns.min(cap);
        }
        if let Some(cap) = limit(spent.max_total_tokens) {
            self.max_total_tokens = Some(self.max_total_tokens.map_or(cap, |own| own.min(cap)));
        }
        if let Some(cap) = spent.max_cost_usd {
            self.max_cost_usd = Some(self.max_cost_usd.map_or(cap, |own| own.min(cap)));
        }
    }

    pub fn from_json(json_str: &str) -> Self {
        if let Ok(mut val) = serde_json::from_str::<serde_json::Value>(json_str) {
            if let Err(error) = crate::agent_presets::apply_agent_preset(&mut val) {
                return Self {
                    request_config_error: Some(error),
                    ..Self::default()
                };
            }
            let (mut guardrails, guardrails_error) = match val.get("guardrails") {
                None => (GuardrailStages::default(), None),
                Some(raw) => match serde_json::from_value::<GuardrailStages>(raw.clone()) {
                    Ok(mut stages) => {
                        stages.normalize();
                        (stages, None)
                    }
                    Err(error) => (
                        GuardrailStages::default(),
                        Some(format!("guardrails: {error}")),
                    ),
                },
            };
            let cost_config_error = validate_cost_config(&val).err();
            let (structured_output_schema, structured_output_config_error) =
                match val.get("structured_output_schema") {
                    None | Some(serde_json::Value::Null) => (None, None),
                    Some(schema @ serde_json::Value::Object(_)) => {
                        match validate_structured_schema_definition(schema) {
                            Ok(()) => (Some(schema.clone()), None),
                            Err(error) => (None, Some(error)),
                        }
                    }
                    Some(_) => (
                        None,
                        Some("structured_output_schema must be a JSON object".to_string()),
                    ),
                };
            let mut request_config_error = crate::request_members::check(&val)
                .err()
                .map(|refusal| crate::request_members::of_type(&refusal).1.to_string())
                .or(guardrails_error);
            // What `check` refused is left unset: the run does not start.
            let pol = crate::request_members::data_plane_policy(&val)
                .ok()
                .flatten();
            // Absent: resolve when source data is given (initial or inherited); the schema declares no default.
            let resolve_source_data_in_rust = val
                .get("resolve_source_data_in_rust")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or_else(|| {
                    ["initial_source_data", "inherited_source_data"]
                        .iter()
                        .any(|key| {
                            val.get(*key)
                                .and_then(serde_json::Value::as_object)
                                .is_some_and(|entries| !entries.is_empty())
                        })
                });
            // The request's `timeout` is the run's model's, before the one its configuration has.
            let model_timeout = [val.get("timeout"), val.pointer("/model/timeout")]
                .into_iter()
                .flatten()
                .find_map(serde_json::Value::as_f64);
            let speculative_draft_model = val
                .get("speculative_draft_model")
                .filter(|value| !crate::speculative::unset_model(value))
                .map(|draft| crate::speculative::draft_model(draft, model_timeout));
            let speculative_draft_model = match speculative_draft_model {
                Some(Ok(model)) => Some(model),
                Some(Err(error)) => {
                    request_config_error.get_or_insert(error);
                    None
                }
                None => None,
            };
            let agent_name = val
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("agent")
                .to_string();
            let sovereign = shared_sovereign_default(
                val.get("sovereign").and_then(|value| value.as_bool()),
                std::env::var("ISH_SOVEREIGN").ok().as_deref(),
            );
            let masker = crate::request_members::known_secrets(&val)
                .ok()
                .flatten()
                .map(crate::permissions::SecretMasker::new)
                .or_else(|| sovereign.then(crate::permissions::SecretMasker::default));
            let mut local_store_error = None;
            let local_persistence = if sovereign
                || val.get("preset").and_then(|value| value.as_str()) == Some("nano")
            {
                local_store(SqliteWalLogger::in_memory(), &mut local_store_error)
            } else {
                None
            };
            let artifact_barrier = val
                .get("artifact_barrier")
                .and_then(|v| v.as_bool())
                .filter(|enabled| *enabled)
                .map(|_| {
                    crate::barrier::ArtifactBarrierConfig::new(
                        val.get("expected_artifacts")
                            .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
                            .unwrap_or_default(),
                        val.get("max_artifact_retries")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(2) as usize,
                    )
                });
            let delegation = ["delegation", "max_depth"]
                .iter()
                .any(|name| val.get(name).is_some_and(|value| !value.is_null()))
                .then(|| {
                    crate::subagents::run_delegation_state(
                        &agent_name,
                        val.get("delegation"),
                        val.get("max_depth").and_then(serde_json::Value::as_i64),
                    )
                })
                .transpose()
                .unwrap_or_else(|refusal| {
                    request_config_error.get_or_insert(refusal.message);
                    None
                });
            let startup_warnings = match val.get("startup_warnings") {
                None | Some(serde_json::Value::Null) => Vec::new(),
                Some(warnings) => serde_json::from_value(warnings.clone()).unwrap_or_else(|_| {
                    request_config_error.get_or_insert_with(|| {
                        "startup_warnings must be an array of warnings".to_string()
                    });
                    Vec::new()
                }),
            };
            Self {
                max_turns: match val.get("max_turns") {
                    Some(serde_json::Value::Null) => usize::MAX,
                    Some(v) => v.as_u64().map_or(DEFAULT_MAX_TURNS, |n| n as usize),
                    None if val.get("preset").and_then(|v| v.as_str()) == Some("coding") => {
                        usize::MAX
                    }
                    None => DEFAULT_MAX_TURNS,
                },
                compaction: val
                    .get("compaction")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true),
                compaction_ceiling: val
                    .get("compaction_ceiling")
                    .and_then(|v| v.as_u64())
                    .filter(|v| *v > 0)
                    .map(|v| v as usize),
                finish_gate: val
                    .get("finish_gate")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                model_limits: ModelLimits::default(),
                context_window_tokens: val
                    .get("context_window_tokens")
                    .and_then(|v| v.as_u64())
                    .filter(|v| *v > 0)
                    .map(|v| v as usize),
                context_max_output_tokens: val
                    .get("context_max_output_tokens")
                    .and_then(|v| v.as_u64())
                    .filter(|v| *v > 0)
                    .map(|v| v as usize),
                enable_circuit_breaker: val
                    .get("enable_circuit_breaker")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true),
                circuit_breaker_threshold: val
                    .get("circuit_breaker_threshold")
                    .and_then(|v| v.as_u64())
                    .and_then(|v| usize::try_from(v).ok())
                    .filter(|v| *v > 0)
                    .unwrap_or(DEFAULT_CIRCUIT_BREAKER_THRESHOLD),
                max_cost_usd: val.get("max_cost_usd").and_then(|v| v.as_f64()),
                prompt_cost_per_million_tokens: val
                    .get("prompt_cost_per_million_tokens")
                    .and_then(|v| v.as_f64())
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .unwrap_or(5.0),
                completion_cost_per_million_tokens: val
                    .get("completion_cost_per_million_tokens")
                    .and_then(|v| v.as_f64())
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .unwrap_or(15.0),
                rates_given: Some(
                    [
                        "prompt_cost_per_million_tokens",
                        "completion_cost_per_million_tokens",
                    ]
                    .iter()
                    .all(|rate| val.get(rate).is_some_and(serde_json::Value::is_number)),
                ),
                cached_prompt_cost_per_million_tokens: val
                    .get("cached_prompt_cost_per_million_tokens")
                    .and_then(|v| v.as_f64())
                    .filter(|v| v.is_finite() && *v >= 0.0),
                cache_write_cost_per_million_tokens: val
                    .get("cache_write_cost_per_million_tokens")
                    .and_then(|v| v.as_f64())
                    .filter(|v| v.is_finite() && *v >= 0.0),
                cost_rate_provenance: val
                    .get("cost_rate_provenance")
                    .and_then(|value| serde_json::from_value(value.clone()).ok()),
                max_total_tokens: val
                    .get("max_total_tokens")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as usize),
                on_budget_exceeded: val
                    .get("on_budget_exceeded")
                    .and_then(|v| v.as_str())
                    .unwrap_or("summarize_and_exit")
                    .to_string(),
                spent: val
                    .get("spent")
                    .and_then(|value| ish_data_plane::approvals::RunSpent::parse(value).ok()),
                delegation,
                usage_scope: val
                    .pointer("/delegation/usage_scope")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                skip_rust_deref: val
                    .get("skip_rust_deref")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                resolve_source_data_in_rust,
                startup_warnings,
                sanitize_literal_arguments: val
                    .get("sanitize_literal_arguments")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                secret_masker: masker,
                wal_logger: local_persistence,
                speculative_draft_model,
                model_timeout,
                speculative_gate: val
                    .get("speculative_gate")
                    .and_then(|value| value.as_str())
                    .unwrap_or("read_only")
                    .to_string(),
                artifact_barrier,
                files: Default::default(),
                data_plane_policy: pol,
                data_plane_access_control: None,
                async_data_plane_access_control: None,
                agent_name,
                max_unfolded_calls: val
                    .get("max_unfolded_calls")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(32) as usize,
                initial_source_data: val
                    .get("initial_source_data")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default(),
                context_archives: None,
                full_tool_results: false,
                max_tool_result_chars: val
                    .get("max_tool_result_chars")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok())
                    .unwrap_or(ish_caps::output_cap::OUTPUT_INLINE_LIMIT),
                inherited_source_data: val
                    .get("inherited_source_data")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default(),
                context_store: None,
                context_publish_excluded_tools: Vec::new(),
                worker_id: val.get("worker_id").and_then(|v| v.as_i64()),
                guardrails: std::mem::take(&mut guardrails),
                request_config_error,
                local_store_error,
                cost_config_error,
                structured_output_schema,
                structured_output_retries: val
                    .get("structured_output_retries")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(1)
                    .min(5) as usize,
                structured_output_config_error,
                ..Default::default()
            }
        } else {
            Self {
                request_config_error: Some("the run configuration is not valid JSON".to_string()),
                ..Self::default()
            }
        }
    }
}

fn shared_sovereign_default(explicit: Option<bool>, environment_value: Option<&str>) -> bool {
    explicit.unwrap_or(environment_value == Some("1"))
}

#[cfg(test)]
mod shared_sovereign_default_tests {
    use super::shared_sovereign_default;

    #[test]
    fn explicit_setting_overrides_shared_environment_default() {
        assert!(shared_sovereign_default(None, Some("1")));
        assert!(!shared_sovereign_default(None, Some("0")));
        assert!(!shared_sovereign_default(Some(false), Some("1")));
        assert!(shared_sovereign_default(Some(true), Some("0")));
    }
}

fn validate_cost_config(value: &serde_json::Value) -> Result<(), String> {
    for key in [
        "prompt_cost_per_million_tokens",
        "completion_cost_per_million_tokens",
        "cached_prompt_cost_per_million_tokens",
        "cache_write_cost_per_million_tokens",
        "max_cost_usd",
    ] {
        if let Some(raw) = value.get(key).filter(|raw| !raw.is_null()) {
            if !raw
                .as_f64()
                .is_some_and(|number| number.is_finite() && number >= 0.0)
            {
                return Err(format!("{key} must be a finite non-negative number"));
            }
        }
    }
    if let Some(raw) = value
        .get("cost_rate_provenance")
        .filter(|raw| !raw.is_null())
    {
        let provenance: CostRateProvenance = serde_json::from_value(raw.clone()).map_err(|_| {
            "cost_rate_provenance must contain source, revision, and expires_at_unix".to_string()
        })?;
        if provenance.source.trim().is_empty() {
            return Err("cost_rate_provenance.source must be non-empty".into());
        }
        if provenance.revision.trim().is_empty() {
            return Err("cost_rate_provenance.revision must be non-empty".into());
        }
        if !provenance.expires_at_unix.is_finite() {
            return Err("cost_rate_provenance.expires_at_unix must be finite".into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod compaction_config_tests {
    use super::{RunnerConfig, DEFAULT_MAX_TURNS};

    #[test]
    fn compaction_is_on_by_default_and_the_ceiling_is_off() {
        for config in [RunnerConfig::default(), RunnerConfig::from_json("{}")] {
            assert!(config.compaction);
            assert_eq!(config.compaction_ceiling, None);
            assert!(!config.finish_gate);
            assert!(config.enable_circuit_breaker);
            assert_eq!(config.max_turns, DEFAULT_MAX_TURNS);
        }
        let set = RunnerConfig::from_json(
            r#"{"compaction":false,"compaction_ceiling":225000,"finish_gate":true}"#,
        );
        assert!(!set.compaction);
        assert_eq!(set.compaction_ceiling, Some(225_000));
        assert!(set.finish_gate);
        assert_eq!(
            RunnerConfig::from_json(r#"{"compaction_ceiling":0}"#).compaction_ceiling,
            None
        );
    }

    #[test]
    fn coding_preset_has_no_turn_cap_unless_the_caller_sets_one() {
        assert_eq!(
            RunnerConfig::from_json(r#"{"preset":"coding"}"#).max_turns,
            usize::MAX
        );
        assert_eq!(
            RunnerConfig::from_json(r#"{"preset":"coding","max_turns":30}"#).max_turns,
            30
        );
        assert_eq!(
            RunnerConfig::from_json(r#"{"preset":"nano"}"#).max_turns,
            10
        );
    }

    #[test]
    fn a_wrong_preset_draft_model_or_guardrail_is_a_fault_of_the_request() {
        for request in [
            r#"{"preset":"future"}"#,
            r#"{"preset":7}"#,
            r#"{"speculative_draft_model":{"providers":[]}}"#,
            r#"{"speculative_draft_model":5}"#,
            r#"{"guardrails":5}"#,
        ] {
            let config = RunnerConfig::from_json(request);
            assert!(
                matches!(
                    config.refused_members(),
                    Err(crate::CoreRunnerError::RequestConfiguration(_))
                ),
                "{request}: {:?}",
                config.refused_members()
            );
        }
    }

    #[test]
    fn a_store_that_cannot_be_made_is_not_the_callers_fault() {
        let mut config = RunnerConfig::default();
        let store: Option<()> =
            super::local_store(Err::<(), _>("disk gone"), &mut config.local_store_error);
        assert!(store.is_none());
        let refused = config.refused_members().unwrap_err();
        assert_eq!(
            refused,
            crate::CoreRunnerError::Other(
                "Could not create local in-memory persistence: disk gone".into()
            )
        );
        assert_eq!(refused.abi_error_details().0, None);
    }

    #[test]
    fn a_negative_number_of_artifact_retries_is_refused() {
        let config = RunnerConfig::from_json(
            r#"{
                "artifact_barrier":true,
                "expected_artifacts":["required.txt"],
                "max_artifact_retries":-1
            }"#,
        );
        assert_eq!(
            config.refused_members(),
            Err(crate::CoreRunnerError::RequestConfiguration(
                "max_artifact_retries must be a non-negative integer".into()
            ))
        );
    }
}

#[cfg(test)]
mod literal_sanitization_config_tests {
    use super::RunnerConfig;

    #[test]
    fn literal_argument_sanitization_defaults_off_and_accepts_opt_in() {
        assert!(!RunnerConfig::default().sanitize_literal_arguments);
        assert!(!RunnerConfig::from_json("{}").sanitize_literal_arguments);
        assert!(
            RunnerConfig::from_json(r#"{"sanitize_literal_arguments":true}"#)
                .sanitize_literal_arguments
        );
    }
}

#[cfg(test)]
mod schema_reference_tests {
    use super::{validate_structured_schema, validate_structured_schema_definition};
    use serde_json::{json, Value};

    #[test]
    fn a_schema_keyword_that_cannot_be_read_is_refused() {
        for (schema, keyword) in [
            (json!({"properties": 5}), "properties"),
            (json!({"$defs": 5}), "$defs"),
            (json!({"patternProperties": 5}), "patternProperties"),
            (json!({"required": "a"}), "required"),
            (json!({"required": [7]}), "required"),
            (json!({"enum": 5}), "enum"),
            (json!({"anyOf": 5}), "anyOf"),
            (json!({"items": 7}), "items"),
            (json!({"additionalProperties": 7}), "additionalProperties"),
            (json!({"maxLength": "3"}), "maxLength"),
            (json!({"minimum": "3"}), "minimum"),
            (json!({"uniqueItems": "yes"}), "uniqueItems"),
            (json!({"$ref": 7}), "$ref"),
        ] {
            let refused = validate_structured_schema_definition(&schema);
            assert!(
                refused.as_ref().is_err_and(|error| error.contains(keyword)),
                "{schema}: {refused:?}"
            );
        }
    }

    #[test]
    fn a_key_a_pattern_matches_is_no_additional_property() {
        for additional in [json!({"type": "string"}), json!(true), json!(false)] {
            let schema = json!({"type": "object", "properties": {"id": {"type": "integer"}},
                "patternProperties": {"^x_": {"type": "integer"}},
                "additionalProperties": additional});
            let errors = validate_structured_schema(&json!({"id": 1, "x_count": 42}), &schema);
            assert!(errors.is_empty(), "{additional}: {errors:?}");
            // The pattern still checks its keys, and a key nothing names is still additional.
            let errors = validate_structured_schema(&json!({"x_count": "no", "y": 7}), &schema);
            assert!(
                errors.iter().any(|error| error.starts_with("$.x_count:")),
                "{errors:?}"
            );
            assert_eq!(
                errors.iter().any(|error| error.starts_with("$.y:")),
                additional != json!(true),
                "{additional}: {errors:?}"
            );
        }
    }

    #[test]
    fn the_forms_a_schema_generator_writes_are_accepted() {
        for schema in [
            json!({"type": "array", "items": true, "additionalItems": false}),
            json!({"type": "array", "items": {"type": "string"}, "minItems": 1.0, "maxItems": 5.0}),
            json!({"type": "object", "additionalProperties": true, "required": []}),
            json!({"type": "object", "additionalProperties": {"type": "integer"},
                "minProperties": 0.0, "maxProperties": 2}),
            json!({"type": ["string", "null"], "minLength": 0.0, "maxLength": 5.0}),
            json!({"const": null}),
            json!({"const": 5}),
            json!({"const": {"a": [1, "b", false]}}),
            json!({"type": "number", "minimum": 1, "exclusiveMinimum": true,
                "maximum": 2.5, "exclusiveMaximum": false}),
            json!({"title": "T", "description": "d", "default": 5, "examples": [1],
                "$comment": "c", "x-order": ["a"], "discriminator": {"propertyName": "kind"},
                "contentEncoding": "base64", "contentMediaType": "text/plain"}),
        ] {
            let accepted = validate_structured_schema_definition(&schema);
            assert!(accepted.is_ok(), "{schema}: {accepted:?}");
        }
    }

    #[test]
    fn a_bound_written_in_any_form_is_checked() {
        for (schema, value, holds) in [
            (json!({"maxLength": 2.0}), json!("abc"), false),
            (json!({"minItems": 2.0}), json!([1]), false),
            (
                json!({"minimum": 1, "exclusiveMinimum": true}),
                json!(1),
                false,
            ),
            (
                json!({"minimum": 1, "exclusiveMinimum": false}),
                json!(1),
                true,
            ),
            (
                json!({"maximum": 1, "exclusiveMaximum": true}),
                json!(1),
                false,
            ),
            (
                json!({"x-order": ["a"], "type": "string"}),
                json!("a"),
                true,
            ),
        ] {
            let errors = validate_structured_schema(&value, &schema);
            assert_eq!(errors.is_empty(), holds, "{schema} {value}: {errors:?}");
        }
    }

    #[test]
    fn a_constraint_that_would_not_be_checked_is_refused() {
        for keyword in ["not", "if", "prefixItems", "contains", "dependentRequired"] {
            let refused = validate_structured_schema_definition(&json!({ keyword: {} }));
            assert!(
                refused.as_ref().is_err_and(|error| error.contains(keyword)),
                "{keyword}: {refused:?}"
            );
        }
    }

    #[test]
    fn a_reference_cycle_that_takes_no_step_into_the_value_is_refused() {
        for schema in [
            json!({"anyOf": [{"$ref": "#"}, {"$ref": "#"}]}),
            json!({"oneOf": [{"$ref": "#"}, {"type": "string"}]}),
            json!({"$ref": "#/$defs/a", "$defs": {
                "a": {"allOf": [{"$ref": "#/$defs/b"}]},
                "b": {"anyOf": [{"$ref": "#/$defs/a"}]},
            }}),
            json!({"type": "object", "properties": {"x": {"$ref": "#/properties/x"}}}),
        ] {
            let refused = validate_structured_schema_definition(&schema);
            assert!(
                refused.as_ref().is_err_and(|error| error.contains("cycle")),
                "{schema}: {refused:?}"
            );
        }
        let tree = json!({"$ref": "#/$defs/node", "$defs": {"node": {
            "type": "object",
            "properties": {"children": {"type": "array", "items": {"$ref": "#/$defs/node"}}},
            "anyOf": [{"required": ["children"]}, {"type": "object"}],
        }}});
        validate_structured_schema_definition(&tree).unwrap();
        let value = json!({"children": [{"children": []}, {}]});
        assert!(validate_structured_schema(&value, &tree).is_empty());
        assert!(!validate_structured_schema(&json!({"children": [1]}), &tree).is_empty());
    }

    /// A check of a reply follows 64 steps that take none into the value, and no more: a longer chain is
    /// refused when it is defined, however long, on a stack of the usual size.
    #[test]
    fn a_chain_of_references_longer_than_a_reply_can_be_checked_through_is_refused() {
        // Defined from its end, so that looking at the definitions in order never goes deep. From the root
        // to the end are `steps`: into the branch, and a reference for each of the others.
        let chain = |steps: usize| {
            let references = steps - 2;
            let mut defs = serde_json::Map::new();
            defs.insert(format!("a{references}"), json!({"type": "string"}));
            for at in (0..references).rev() {
                let next = json!({"$ref": format!("#/$defs/a{}", at + 1)});
                defs.insert(format!("a{at}"), next);
            }
            json!({"$defs": Value::Object(defs), "allOf": [{"$ref": "#/$defs/a0"}]})
        };
        let longest = chain(64);
        validate_structured_schema_definition(&longest).unwrap();
        assert!(validate_structured_schema(&json!("x"), &longest).is_empty());
        for steps in [65, 100_000] {
            let refused = validate_structured_schema_definition(&chain(steps));
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|error| error.contains("at most 64")),
                "{steps}: {refused:?}"
            );
        }
    }

    /// Each level refers twice to the next, which is 2^30 ways down to the last.
    #[test]
    fn a_schema_that_branches_at_every_level_is_checked_once_for_each_level() {
        let mut levels = serde_json::Map::new();
        for level in 0..30 {
            let next = json!({"$ref": format!("#/$defs/l{}", level + 1)});
            levels.insert(format!("l{level}"), json!({"anyOf": [next.clone(), next]}));
        }
        levels.insert("l30".into(), json!({"type": "string"}));
        let schema = json!({"$ref": "#/$defs/l0", "$defs": Value::Object(levels)});
        validate_structured_schema_definition(&schema).unwrap();
        assert!(validate_structured_schema(&json!("x"), &schema).is_empty());
        assert!(!validate_structured_schema(&json!(1), &schema).is_empty());
    }

    #[test]
    fn steps_into_the_value_do_not_count_as_references_followed() {
        let tree = json!({"type": "object", "properties": {
            "children": {"type": "array", "items": {"$ref": "#"}},
        }});
        validate_structured_schema_definition(&tree).unwrap();
        let nested = |leaf: Value| (0..40).fold(leaf, |child, _| json!({"children": [child]}));
        let errors = validate_structured_schema(&nested(json!({})), &tree);
        assert!(errors.is_empty(), "{errors:?}");
        let errors = validate_structured_schema(&nested(json!(1)), &tree);
        assert!(
            errors.iter().any(|error| error.contains("wrong JSON type")),
            "{errors:?}"
        );
    }

    /// A schema that was not checked when it was defined still ends the check of a reply.
    #[test]
    fn references_that_take_no_step_into_the_value_still_end() {
        let looping = json!({"$ref": "#"});
        let errors = validate_structured_schema(&json!(1), &looping);
        assert!(errors[0].contains("refers to itself"), "{errors:?}");
        let mut defs = serde_json::Map::new();
        for at in 0..100 {
            let next = json!({"$ref": format!("#/$defs/a{}", at + 1)});
            defs.insert(format!("a{at}"), next);
        }
        defs.insert("a100".into(), json!({"type": "string"}));
        let chain = json!({"$ref": "#/$defs/a0", "$defs": Value::Object(defs)});
        let errors = validate_structured_schema(&json!("x"), &chain);
        assert!(errors[0].contains("depth exceeded"), "{errors:?}");
    }
}
