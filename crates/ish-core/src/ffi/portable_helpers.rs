//! Stateless validators, normalizers and handle accessors that the former Python (PyO3) and the
//! Node (napi) bindings exposed as private native helpers.
//!
//! Each operation here wraps one existing Rust function and adds no behaviour of its own, so a
//! host that reaches Rust only through the C ABI (`ish_ffi_call`) gets exactly what the native
//! binding gave it. Request errors use the normal error envelope; a validator answers
//! `{"valid": true}` or fails with the validation message.

use super::handles::UniversalHandleRegistry;
use crate::types::ChatMessage;
use base64::Engine as _;
use serde_json::{json, Value};

pub(super) const OPERATIONS: &[&str] = &[
    "agent.options.validate",
    "tool.names.validate",
    "tool.execution_metadata.normalize",
    "tool.operation.request",
    "tool.operation.result",
    "tool.schema_from_signature",
    "approval.actions.validate",
    "approval.actions.index",
    "runner.checkpoint.validate_controls",
    "runner.checkpoint.fingerprint",
    "runner.options.validate",
    "runner.transcript.new_run_messages",
    "runner.transcript.after_persisted_prefix",
    "model.provider.resolve",
    "model.generate",
    "schema.minify",
    "output.extract_structured_json",
    "trace.context.parse_headers",
    "stream.demand.validate",
    "workflow.step_cache_key",
    "workflow.step_input_matches",
    "guardrail.check_all",
    "otel.hex",
    "sqlite.path_is_memory",
    "a2a.limits",
    "a2a.stats",
    "data.blob.len",
    "data.blob.clear_cache",
    "persistence.info",
    "persistence.step.result",
    "persistence.span.list_all",
    "persistence.latency_samples",
    "sandbox.resolve",
];

/// A host stream consumer's demand (a Reactive Streams `request(n)`): a positive integer, else
/// `invalid_argument` with the message 'request must be positive'.
pub(super) fn positive_demand(demand: &Value) -> Result<i64, String> {
    match demand.as_i64() {
        Some(demand) if demand > 0 => Ok(demand),
        _ => Err(super::invalid_argument("request must be positive")),
    }
}

fn handle(args: &Value) -> &str {
    args.get("handle").and_then(Value::as_str).unwrap_or("")
}

fn required<'a>(args: &'a Value, op: &str, name: &str) -> Result<&'a Value, String> {
    match args.get(name) {
        None | Some(Value::Null) => Err(super::invalid_argument(format!("{op} requires {name}"))),
        Some(value) => Ok(value),
    }
}

fn required_str<'a>(args: &'a Value, op: &str, name: &str) -> Result<&'a str, String> {
    required(args, op, name)?
        .as_str()
        .ok_or_else(|| super::invalid_type(format!("{op} {name} must be a string")))
}

fn optional_str<'a>(args: &'a Value, op: &str, name: &str) -> Result<Option<&'a str>, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(super::invalid_type(format!("{op} {name} must be a string"))),
    }
}

fn array<'a>(args: &'a Value, op: &str, name: &str) -> Result<&'a Vec<Value>, String> {
    required(args, op, name)?
        .as_array()
        .ok_or_else(|| super::invalid_type(format!("{op} {name} must be an array")))
}

fn messages(
    args: &Value,
    op: &str,
    name: &str,
    optional: bool,
) -> Result<Vec<ChatMessage>, String> {
    match args.get(name) {
        None | Some(Value::Null) if optional => Ok(Vec::new()),
        _ => serde_json::from_value(required(args, op, name)?.clone())
            .map_err(|error| crate::ffi::invalid_argument(format!("invalid {name}: {error}"))),
    }
}

/// An optional list a run's history is compared with: its tool calls are held as the run holds them.
fn stored_messages(args: &Value, op: &str, name: &str) -> Result<Vec<ChatMessage>, String> {
    let mut stored = messages(args, op, name, true)?;
    ish_data_plane::types::object_arguments(&mut stored);
    Ok(stored)
}

pub(super) fn dispatch(
    op: &str,
    args: &Value,
    reg: &UniversalHandleRegistry,
) -> Option<Result<Value, String>> {
    if !OPERATIONS.contains(&op) {
        return None;
    }
    Some(run(op, args, reg))
}

fn run(op: &str, args: &Value, reg: &UniversalHandleRegistry) -> Result<Value, String> {
    match op {
        "agent.options.validate" => {
            let options = required(args, op, "options")?;
            if !options.is_object() {
                return Err(super::invalid_type("options must be an object"));
            }
            // The options do not say whether a host model provider serves them, whose own options `model_config`
            // then is: its keys are checked by the call that runs the agent.
            super::agent_definition::checked_agent(options, true)?;
            super::host_persistence::hooks_of(options)?;
            super::check_approved_actions(options)?;
            // The identity defaults a host keeps on its agent object come from Rust.
            let mut answer = json!({
                "valid": true,
                "name": super::resolved_agent_name(options),
                "max_depth": super::resolved_max_depth(options),
            });
            if let Some(warning) = super::on_budget_exceeded_warning(options) {
                answer["warnings"] = json!([warning]);
            }
            Ok(answer)
        }
        "tool.names.validate" => {
            let tools = match args.get("tools") {
                Some(Value::Array(tools)) => tools.clone(),
                _ => array(args, op, "names")?
                    .iter()
                    .map(|name| json!({"name": name}))
                    .collect(),
            };
            super::validate_unique_tool_names(&tools)?;
            Ok(json!({"valid": true}))
        }
        "tool.execution_metadata.normalize" => {
            let descriptor = required(args, op, "descriptor")?;
            super::request_walk::tool(descriptor, "descriptor")?;
            let normalized =
                ish_data_plane::tool_backend::normalize_tool_execution_metadata(descriptor)?;
            Ok(json!({
                "read_only": normalized.read_only,
                "mutates": normalized.mutates,
                "parallel_safe": normalized.parallel_safe,
            }))
        }
        "tool.operation.request" => {
            let tool = required(args, op, "tool")?;
            let operation = super::operation_tool_operation(tool)?;
            let base_payload = tool.get("base_payload").cloned().unwrap_or(Value::Null);
            let arguments_field = optional_str(tool, op, "arguments_field")?;
            let arguments = args.get("arguments").cloned().unwrap_or(Value::Null);
            let name = optional_str(tool, op, "name")?.unwrap_or("");
            let schema = super::operation_tool_schema(tool)?;
            let payload = super::operation_tool_payload(
                name,
                &schema,
                &base_payload,
                arguments_field,
                &arguments,
            )
            .map_err(super::invalid_argument)?;
            Ok(json!({"operation": operation, "payload": payload}))
        }
        "tool.operation.result" => {
            let tool = required(args, op, "tool")?;
            // Without a result_text_field the result is the data as JSON text, which the host encodes
            // itself so the text keeps the member order of the response it received (`text` is null).
            let data = args.get("data").cloned().unwrap_or(Value::Null);
            match optional_str(tool, op, "result_text_field")? {
                Some(field) => {
                    Ok(json!({"text": super::operation_tool_result_text(Some(field), &data)?}))
                }
                None => Ok(json!({"text": null})),
            }
        }
        "tool.schema_from_signature" => ish_data_plane::schema::schema_from_signature(args)
            .map_err(crate::ffi::invalid_argument),
        "approval.actions.validate" => {
            ish_data_plane::approvals::validate_approved_actions(array(
                args,
                op,
                "approved_actions",
            )?)
            .map_err(crate::ffi::invalid_argument)?;
            Ok(json!({"valid": true}))
        }
        "approval.actions.index" => {
            let actions = array(args, op, "approved_actions")?;
            let tool_name = required_str(args, op, "tool_name")?;
            let arguments = required(args, op, "arguments")?;
            Ok(json!({
                "index": crate::approvals::approved_action_index(actions, tool_name, arguments)
            }))
        }
        "runner.checkpoint.validate_controls" => {
            let resume = match args.get("resume_checkpoint") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(resume)) => *resume,
                Some(_) => {
                    return Err(super::invalid_type(format!(
                        "{op} resume_checkpoint must be a boolean"
                    )))
                }
            };
            super::validate_runner_checkpoint_controls(
                optional_str(args, op, "checkpoint_run_id")?,
                resume,
                optional_str(args, op, "execution_fingerprint")?,
            )?;
            Ok(json!({"valid": true}))
        }
        "runner.checkpoint.fingerprint" => {
            let explicit = optional_str(args, op, "execution_fingerprint")?;
            let config = match args.get("model_config") {
                None | Some(Value::Null) => None,
                Some(value) if value.is_object() => Some(value),
                Some(_) => return Err(super::invalid_type("model_config must be an object")),
            };
            let fingerprint = if explicit.is_some() {
                crate::fingerprint::checkpoint_execution_fingerprint(None, explicit)
            } else {
                crate::fingerprint::checkpoint_execution_fingerprint(config, None)
            }
            .map_err(crate::ffi::invalid_argument)?;
            Ok(json!({"fingerprint": fingerprint}))
        }
        "runner.options.validate" => {
            let worker_id = args.get("worker_id").cloned().unwrap_or(Value::Null);
            let timeout = match args.get("timeout_seconds") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_f64()
                        .ok_or_else(|| super::invalid_type("timeout must be a number"))?,
                ),
            };
            if timeout.is_some_and(|seconds| !seconds.is_finite() || seconds <= 0.0) {
                return Err(super::invalid_argument(
                    "timeout_seconds must be a positive finite number",
                ));
            }
            super::validate_runner_execution_options(&worker_id, timeout)?;
            Ok(json!({"valid": true, "worker_id": worker_id.as_i64()}))
        }
        "runner.transcript.new_run_messages" => {
            let history = messages(args, op, "history", false)?;
            let previous = stored_messages(args, op, "previous_history")?;
            let prompt = optional_str(args, op, "user_prompt")?.unwrap_or("");
            Ok(json!({
                "messages": crate::runner::transcript::new_run_history_messages(&history, &previous, prompt)
            }))
        }
        "runner.transcript.after_persisted_prefix" => {
            let history = messages(args, op, "history", false)?;
            let persisted = stored_messages(args, op, "persisted_session_history")?;
            let caller = stored_messages(args, op, "caller_history")?;
            let prompt = optional_str(args, op, "user_prompt")?.unwrap_or("");
            Ok(json!({
                "messages": crate::runner::transcript::messages_after_persisted_session_prefix(
                    &history, &persisted, prompt, &caller)
            }))
        }
        "model.provider.resolve" => {
            let model = required_str(args, op, "model")?;
            let configured = optional_str(args, op, "base_url")?
                .map(str::to_owned)
                .or_else(|| {
                    std::env::var("OPENAI_BASE_URL")
                        .ok()
                        .filter(|value| !value.is_empty())
                });
            // `provider:name` names its provider; an explicit `provider` member must agree with the prefix.
            let (prefixed, name) =
                crate::models::config::parse_model_string(model, configured.as_deref())
                    .map_err(super::invalid_argument)?;
            let explicit = optional_str(args, op, "provider")?;
            let provider = match explicit {
                Some(explicit) if name.len() != model.len() && explicit != prefixed => {
                    return Err(super::invalid_argument(format!(
                        "model '{model}' names provider '{prefixed}' but provider '{explicit}' was given"
                    )))
                }
                _ => crate::models::config::resolve_provider(explicit, name, configured.as_deref())?,
            };
            Ok(json!({"provider": provider}))
        }
        "model.generate" => {
            let timeout = match args.get("timeout") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_f64()
                        .ok_or_else(|| super::invalid_type("timeout must be a number"))?,
                ),
            };
            let configuration = super::agent_definition::resolve_model_members(args)?
                .ok_or_else(|| super::invalid_argument("model.generate requires model"))?;
            let backend = crate::models::config::model_backend_from_config(&configuration, timeout)
                .map_err(super::caller_mistake)?;
            // `prompt` is the user message that follows the earlier `messages`.
            let mut history = match args.get("messages") {
                None | Some(Value::Null) => Vec::new(),
                Some(_) => messages(args, op, "messages", false)?,
            };
            history.push(crate::types::ChatMessage::user(required_str(
                args, op, "prompt",
            )?));
            let tools = match args.get("tools") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(tools)) => tools.clone(),
                Some(_) => return Err(super::invalid_type("tools must be an array")),
            };
            // The call's token ends the wait, also while the provider has not answered.
            let cancel = super::call_cancellation().unwrap_or_default();
            let response = super::run_on_shared_ffi_runtime(async move {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => None,
                    response = backend
                        .generate_with_tools_and_schema_model_error(&history, &tools, None) => Some(response),
                }
            })?
            .ok_or(super::OPERATION_CANCELLED)?
            .map_err(model_call_error)?;
            serde_json::to_value(response).map_err(|error| error.to_string())
        }
        "schema.minify" => Ok(json!({
            "schema": crate::schema::minify_json_schema(required(args, op, "schema")?)
        })),
        "output.extract_structured_json" => {
            let content = required_str(args, op, "content")?;
            Ok(json!({"value": crate::engine::parse_structured_json(content)?}))
        }
        "stream.demand.validate" => {
            let demand = positive_demand(required(args, op, "demand")?)?;
            Ok(json!({"demand": demand}))
        }
        "trace.context.parse_headers" => {
            let value = required(args, op, "headers")?;
            let context = crate::interceptors::TraceContext::parse_headers(value)
                .map_err(super::invalid_argument)?;
            Ok(json!({
                "trace_id": context.traceparent.trace_id,
                "trace_context": value,
            }))
        }
        "workflow.step_cache_key" => Ok(json!({
            "key": ish_workflows::step_execution_cache_key(
                required_str(args, op, "name")?,
                required_str(args, op, "step_key")?,
                &args
                    .get("input")
                    .ok_or_else(|| super::invalid_argument(format!("{op} needs an input")))?
                    .to_string(),
            )?
        })),
        "workflow.step_input_matches" => Ok(json!({
            "matches": ish_workflows::step_input_matches(
                &args
                    .get("stored")
                    .ok_or_else(|| super::invalid_argument(format!("{op} needs a stored value")))?
                    .to_string(),
                &args
                    .get("current")
                    .ok_or_else(|| super::invalid_argument(format!("{op} needs a current value")))?
                    .to_string(),
            )?
        })),
        "guardrail.check_all" => {
            // The command a tool is about to run is checked at the `tool_input` stage unless a `stage` is given.
            let stage = optional_str(args, op, "stage")?.unwrap_or("tool_input");
            if !matches!(stage, "tool_input" | "tool_output") {
                return Err(crate::ffi::invalid_argument(format!(
                    "unsupported tool guardrail stage: {stage}"
                )));
            }
            let payload = required_str(args, op, "command")?;
            let mut checkers = Vec::new();
            for name in array(args, op, "handles")? {
                let name = name
                    .as_str()
                    .ok_or_else(|| super::invalid_type("handles must be strings"))?;
                checkers.push(
                    reg.guardrails
                        .get(name)
                        .ok_or_else(|| crate::ffi::invalid_argument("Invalid guardrail handle"))?
                        .clone(),
                );
            }
            let violation =
                crate::interceptors::check_guardrail_checkers(&checkers, stage, payload);
            Ok(json!({
                "violation": violation.map(|(stage, violation_type, message)| {
                    json!({"stage": stage, "violation_type": violation_type, "message": message})
                })
            }))
        }
        "otel.hex" => {
            let length = args
                .get("length")
                .and_then(Value::as_u64)
                .and_then(|length| usize::try_from(length).ok())
                // A SHA-256 digest, which answers for a value that is not hex, has 64 characters.
                .filter(|length| *length <= 64)
                .ok_or_else(|| {
                    super::invalid_argument(
                        "otel.hex requires a non-negative integer length of at most 64",
                    )
                })?;
            Ok(
                json!({"hex": crate::interceptors::to_otel_hex(required_str(args, op, "value")?, length)}),
            )
        }
        "sqlite.path_is_memory" => Ok(json!({
            "memory": super::persistence_path_is_memory(optional_str(args, op, "path")?)?
        })),
        "a2a.limits" => Ok(json!({
            "default_capacity": crate::protocols::DEFAULT_A2A_MESSAGE_LOG_CAPACITY,
            "default_max_bytes": crate::protocols::DEFAULT_A2A_MESSAGE_LOG_MAX_BYTES,
        })),
        "a2a.stats" => {
            let log = reg
                .a2a_logs
                .get(handle(args))
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid A2A log handle"))?;
            Ok(json!({
                "retained_bytes": log.retained_bytes(),
                "max_messages": log.max_messages(),
                "max_bytes": log.max_bytes(),
            }))
        }
        "data.blob.len" => {
            let table = reg
                .blob_tables
                .get(handle(args))
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid blob table handle"))?;
            Ok(json!({"len": table.len()}))
        }
        "data.blob.clear_cache" => {
            reg.blob_tables
                .get(handle(args))
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid blob table handle"))?
                .clear_cache();
            Ok(json!({"cleared": true}))
        }
        "persistence.info" => {
            let logger = reg
                .persistence
                .get(handle(args))
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            Ok(json!({"wal_mode": logger.wal_mode()}))
        }
        "persistence.step.result" => {
            let logger = reg
                .persistence
                .get(handle(args))
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let record = logger
                .get_step_result(
                    required_str(args, op, "workflow_id")?,
                    required_str(args, op, "step_name")?,
                    optional_str(args, op, "step_key")?,
                )
                .map_err(|error| error.to_string())?;
            Ok(json!({"step": record.map(|r| json!({
                "snapshot_id": r.snapshot_id, "workflow_id": r.workflow_id,
                "step_name": r.step_name, "step_key": r.step_key, "status": r.status,
                "input": r.input_json.and_then(|text| serde_json::from_str::<Value>(&text).ok()),
                "output": r.output_json.and_then(|text| serde_json::from_str::<Value>(&text).ok()),
                "error": r.error, "duration_ms": r.duration_ms,
            }))}))
        }
        "persistence.span.list_all" => {
            let logger = reg
                .persistence
                .get(handle(args))
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            let traces = logger
                .list_spans_by_trace()
                .map_err(|error| error.to_string())?;
            Ok(
                json!({"traces": traces.into_iter().map(|(trace_id, spans)| json!({
                "trace_id": trace_id,
                "spans": spans.into_iter().map(|(span_id, trace_id, parent_span_id, name, entity_type, output_json, duration_ms)| json!({
                    "span_id": span_id, "trace_id": trace_id, "parent_span_id": parent_span_id,
                    "name": name, "entity_type": entity_type, "output_text": output_json,
                    "duration_ms": duration_ms, "status": "completed",
                })).collect::<Vec<_>>(),
            })).collect::<Vec<_>>()}),
            )
        }
        "persistence.latency_samples" => {
            let logger = reg
                .persistence
                .get(handle(args))
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
            Ok(json!({"samples": logger.commit_latency_samples()}))
        }
        "sandbox.resolve" => {
            let sandbox = reg
                .sandboxes
                .get(handle(args))
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid sandbox handle"))?;
            let path = required_str(args, op, "path")?;
            let resolved = match sandbox.value() {
                crate::caps::Sandbox::Local(sandbox) => sandbox
                    .resolve(path)
                    .map_err(super::sandbox_fs::sandbox_error_code)?
                    .to_string_lossy()
                    .into_owned(),
                crate::caps::Sandbox::Separate(sandbox) => sandbox
                    .resolve(path)
                    .map_err(super::sandbox_fs::sandbox_error_code)?,
            };
            Ok(json!({"path": resolved}))
        }
        _ => unreachable!("portable_helpers::OPERATIONS lists every operation run() handles"),
    }
}

/// SHA-256 over raw bytes (`data`, a `bytes` member) with an optional forced backend, answering the digest and
/// the backend that computed it, as the native `hash_sha256` helper did.
pub(super) fn sha256_bytes(args: &Value) -> Result<Option<Value>, String> {
    // A `text` that is no string is refused, never hashed as the empty one.
    if args
        .get("text")
        .is_some_and(|text| !text.is_null() && !text.is_string())
    {
        return Err(super::invalid_type("text must be a string"));
    }
    let data =
        match args.get("data") {
            None | Some(Value::Null) => {
                if args.get("forced_backend").is_none_or(Value::is_null) {
                    return Ok(None);
                }
                args.get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .as_bytes()
                    .to_vec()
            }
            Some(Value::String(encoded)) => base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .map_err(|error| format!("data is not valid base64: {error}"))?,
            Some(_) => return Err(super::invalid_type("data must be a base64 string")),
        };
    let forced = super::overrides::choice(
        args,
        "forced_backend",
        &["software-scalar", "aarch64-crypto", "apple-commoncrypto"],
    )?;
    let (digest, info) = crate::crypto::hash_sha256_with_backend(&data, forced);
    Ok(Some(json!({
        "sha256": digest,
        "hash_algorithm": info.hash_algorithm,
        "backend": info.backend,
        "cpu_features": info.cpu_features,
        "payload_bytes": info.payload_bytes,
    })))
}

/// A failed `model.generate` has the code and details an agent run gives the same failure
/// (`model_failure`, a request that ran out its `timeout` included; `auth_required` without a key).
pub(super) fn model_call_error(error: crate::models::ModelError) -> String {
    super::typed_runner_error_text(&error.into())
}
