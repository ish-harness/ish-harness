//! The agent definition: what an agent is, apart from one run of it (simple API, rules 2, 7, 10, 12, 13, 18).
//!
//! [`AgentDefinition`] holds every member that defines an agent; [`AgentRunRequest`] is the `agent.run` request: the
//! definition flattened in with serde (`#[serde(flatten)]`) beside the per-run members. Both are declared by one macro
//! invocation that also publishes the member lists ([`AgentDefinition::MEMBERS`], [`AgentRunRequest::PER_RUN_MEMBERS`]), so the
//! two lists cannot drift from the structs, and a test keeps both equal to the published `agent.run` request schema.
//!
//! [`prepare_agent_request`] is the single entry check of the definition. It refuses the removed names (`agent_name`,
//! `system_prompt`), the host-side members (functions are never sent), a model given twice (`model` and `model_config`) and
//! both skill members; resolves the `model` string (`provider:name`, see `model.provider.resolve`); and expands tool parameters
//! (`"city: string, days: integer?"`) wherever a tool descriptor enters Rust. [`RunResources`] holds what one run creates for
//! its string members (`skill_paths` builds a catalog, `mcp_servers` start transports) and releases it when the run ends.

use super::agent_request::operation_data;
use super::host_argument_checks::{model_config_members, unknown_option};
use super::{invalid_argument, invalid_type};
use crate::engine::speculative::unset_model;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// Whether a member is unset (absent, null, an empty list or `false`), so serialising leaves it out: a member a request does not
/// have is absent, never null.
trait Unset {
    fn is_unset(&self) -> bool;
}

impl<T> Unset for Option<T> {
    fn is_unset(&self) -> bool {
        self.is_none()
    }
}

impl<T> Unset for Vec<T> {
    fn is_unset(&self) -> bool {
        self.is_empty()
    }
}

impl Unset for bool {
    fn is_unset(&self) -> bool {
        !*self
    }
}

fn is_unset<T: Unset>(member: &T) -> bool {
    member.is_unset()
}

macro_rules! agent_members {
    (
        definition { $($(#[$dmeta:meta])* $dfield:ident : $dtype:ty,)* }
        per_run { $($(#[$rmeta:meta])* $rfield:ident : $rtype:ty,)* }
    ) => {
        /// Every member that defines an agent (everything of an `agent.run` request except the per-run members).
        #[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
        pub(crate) struct AgentDefinition {
            $(
                $(#[$dmeta])*
                #[serde(default, skip_serializing_if = "is_unset")]
                pub $dfield: $dtype,
            )*
            /// Members this struct does not name, such as what Rust writes on a planned request: kept as they are.
            #[serde(flatten)]
            pub extra: Map<String, Value>,
        }

        impl AgentDefinition {
            /// The names of the definition members, in declaration order.
            #[cfg(test)]
            pub(crate) const MEMBERS: &'static [&'static str] = &[$(stringify!($dfield)),*];
        }

        /// The `agent.run` request: the agent definition and the members of one run.
        #[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
        pub(crate) struct AgentRunRequest {
            #[serde(flatten)]
            pub definition: AgentDefinition,
            $(
                $(#[$rmeta])*
                #[serde(default, skip_serializing_if = "is_unset")]
                pub $rfield: $rtype,
            )*
        }

        impl AgentRunRequest {
            /// The names of the per-run members, in declaration order: they exist only here, never in the definition.
            pub(crate) const PER_RUN_MEMBERS: &'static [&'static str] = &[$(stringify!($rfield)),*];
        }
    };
}

agent_members! {
    definition {
        // Identity, model and prompt.
        name: Option<String>,
        instructions: Option<String>,
        /// A model string: `provider:name` or a bare name (`model.provider.resolve`).
        model: Option<String>,
        /// The full model configuration; refused beside `model`.
        model_config: Option<Value>,
        speculative_draft_model: Option<Value>,
        speculative_gate: Option<Value>,
        reasoning_effort: Option<Value>,
        preset: Option<Value>,
        sovereign: Option<Value>,
        // Tools, subagents and workflows.
        tools: Vec<Value>,
        workflows: Vec<Value>,
        subagents: Vec<Value>,
        host_subagents: Vec<Value>,
        registered_tools: Option<Value>,
        delegation: Option<Value>,
        max_depth: Option<Value>,
        pass_by_reference: Option<Value>,
        // Objects the agent takes (handles on the wire): Rust adds each one's tools and prompt block.
        context_handle: Option<String>,
        context_keys: Option<Value>,
        context_storage_dir: Option<Value>,
        context_default_key: Option<Value>,
        skill_catalog_handle: Option<String>,
        /// Skill directories: Rust builds a catalog from them for one run and releases it at the end.
        skill_paths: Vec<String>,
        max_active_skills: Option<Value>,
        max_skill_prompt_items: Option<Value>,
        catalog_format: Option<Value>,
        memory_handle: Option<String>,
        sandbox_handle: Option<String>,
        plan_handle: Option<String>,
        event_bus_handle: Option<String>,
        persistence_handle: Option<String>,
        data_policy_handle: Option<String>,
        secret_masker_handle: Option<String>,
        object_table_handle: Option<String>,
        blob_table_handle: Option<String>,
        /// MCP clients the agent takes (handles on the wire).
        mcp_client_handles: Vec<String>,
        /// MCP servers as strings: a command line or an `http(s)` URL; Rust starts them for one run and stops them at the end.
        mcp_servers: Vec<String>,
        /// Whether the agent gets the web tools.
        web: bool,
        // Host members: functions the host keeps, never sent (x-ish-host).
        on_event: Option<Value>,
        on_lifecycle: Option<Value>,
        on_tool_stage: Option<Value>,
        policy_handler: Option<Value>,
        model_handler: Option<Value>,
        async_model_handler: Option<Value>,
        draft_model_handler: Option<Value>,
        persistence_hooks: Option<Value>,
        // Limits, costs and policies.
        max_turns: Option<Value>,
        timeout: Option<Value>,
        circuit_breaker_threshold: Option<Value>,
        enable_circuit_breaker: Option<Value>,
        max_cost_usd: Option<Value>,
        cost_rate_provenance: Option<Value>,
        prompt_cost_per_million_tokens: Option<Value>,
        completion_cost_per_million_tokens: Option<Value>,
        cached_prompt_cost_per_million_tokens: Option<Value>,
        cache_write_cost_per_million_tokens: Option<Value>,
        max_total_tokens: Option<Value>,
        on_budget_exceeded: Option<Value>,
        tool_errors: Option<Value>,
        structured_output_schema: Option<Value>,
        structured_output_retries: Option<Value>,
        guardrails: Option<Value>,
        lifecycle_observers: Option<Value>,
        // Context handling.
        compaction: Option<Value>,
        compaction_ceiling: Option<Value>,
        finish_gate: Option<Value>,
        max_tool_result_chars: Option<Value>,
        tool_toggles: Option<Value>,
        context_window_tokens: Option<Value>,
        // Data handling.
        skip_rust_deref: Option<Value>,
        resolve_source_data_in_rust: Option<Value>,
        sanitize_literal_arguments: Option<Value>,
        max_unfolded_calls: Option<Value>,
        known_secrets: Option<Value>,
        expected_artifacts: Option<Value>,
        artifact_barrier: Option<Value>,
        max_artifact_retries: Option<Value>,
        initial_source_data: Option<Value>,
        inherited_source_data: Option<Value>,
        worker_id: Option<Value>,
        data_plane_policy: Option<Value>,
        // Persistence and checkpoints.
        session_id: Option<Value>,
        host_persistence: Option<Value>,
        execution_fingerprint: Option<Value>,
        // Prompt pieces a host composed (agent.request.compose).
        context_tools: Vec<Value>,
        context_host_entries: Vec<Value>,
        context_projections: Vec<Value>,
        context_prompt: Option<Value>,
        skill_prompt: Option<Value>,
        host_warnings: Option<Value>,
    }
    per_run {
        user_prompt: Option<String>,
        history: Option<Value>,
        spent: Option<Value>,
        approved_actions: Option<Value>,
        resume_checkpoint: Option<Value>,
        checkpoint_run_id: Option<Value>,
        stream_handle: Option<String>,
        trace_id: Option<String>,
        trace_context: Option<Value>,
    }
}

/// The members a host keeps and never sends (`x-ish-host` in the schema): its functions.
pub(crate) const HOST_MEMBERS: &[&str] = &[
    "on_event",
    "on_lifecycle",
    "on_tool_stage",
    "policy_handler",
    "model_handler",
    "async_model_handler",
    "draft_model_handler",
    "persistence_hooks",
];

/// The member names of 0.1.8 that were removed, with their replacements.
const REMOVED_MEMBERS: &[(&str, &str)] =
    &[("agent_name", "name"), ("system_prompt", "instructions")];

impl AgentRunRequest {
    /// Read an `agent.run` request. A member of the wrong JSON type is `invalid_argument`.
    pub(crate) fn parse(request: &Value) -> Result<Self, String> {
        // Null and absent are the same member (the wire sends null for an unset one).
        let mut request = request.clone();
        if let Some(members) = request.as_object_mut() {
            members.retain(|_, value| !value.is_null());
        }
        serde_json::from_value(request)
            .map_err(|error| invalid_argument(format!("invalid agent request: {error}")))
    }

    /// The request as JSON again (unset members absent).
    pub(crate) fn into_value(self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

fn present(request: &Value, key: &str) -> bool {
    request.get(key).is_some_and(|value| !value.is_null())
}

/// Check the definition members of an `agent.run` request and return the request the run works on: aliases refused, host members
/// refused, the model resolved to its configuration, tool parameters expanded. A request that is not an object is returned as it
/// is (the run reports it).
#[cfg(test)]
pub(crate) fn prepare_agent_request(request: &Value) -> Result<Value, String> {
    prepare_agent_request_for(request, false)
}

/// The model of a sub-agent or of a draft: a model string, read as the run's `model` is, or a configuration
/// ([`model_config_members`]). In a configuration and in each member of its cascade, `model` is a name, a string;
/// `ModelConfig`, by which they are read, declares no `model`, so it is judged here, as the request walk judges it
/// where it reads a provider.
fn child_model_members(path: &str, model: &mut Value) -> Result<(), String> {
    if let Some(name) = model.as_str() {
        return model_configuration(name).map(drop);
    }
    let at = path.strip_prefix("request.").unwrap_or(path);
    if !model.is_object() {
        return Err(super::invalid_type(format!(
            "{at} must be a string or an object"
        )));
    }
    let named = |at: &str, configuration: &Value| {
        let name = configuration.get("model");
        if name.is_some_and(|name| !name.is_null() && !name.is_string()) {
            return Err(invalid_type(format!("{at}.model must be a string")));
        }
        Ok(())
    };
    named(at, model)?;
    let members = model.get("providers").and_then(Value::as_array);
    for (index, member) in members.into_iter().flatten().enumerate() {
        named(&format!("{at}.providers[{index}]"), member)?;
    }
    model_config_members("agent.run", path, model, true)
}

/// What stands beside `"host": true` in a draft model: what Rust reads of a model the host serves.
const HOST_DRAFT_MEMBERS: [(&str, &str); 3] = [
    ("host", "a boolean"),
    ("images", "a boolean"),
    ("model", "a string"),
];

/// The draft model: a child's model, or `{"host": true}` for one the host serves. `"host": false` says nothing.
fn draft_model_members(draft: &mut Value) -> Result<(), String> {
    let path = "request.speculative_draft_model";
    let at = "speculative_draft_model";
    let host = draft.get("host").filter(|host| !host.is_null());
    let Some(host) = host else {
        return child_model_members(path, draft);
    };
    let host = host
        .as_bool()
        .ok_or_else(|| invalid_type(format!("{at}.host must be a boolean")))?;
    let Some(object) = draft.as_object_mut() else {
        return Ok(());
    };
    if !host {
        object.remove("host");
        return child_model_members(path, draft);
    }
    for (key, value) in object.iter().filter(|(_, value)| !value.is_null()) {
        let Some((_, kind)) = HOST_DRAFT_MEMBERS.iter().find(|(name, _)| name == key) else {
            let names = HOST_DRAFT_MEMBERS.map(|(name, _)| name).to_vec();
            return Err(unknown_option(key, path, names));
        };
        let fits = if *kind == "a string" {
            value.is_string()
        } else {
            value.is_boolean()
        };
        if !fits {
            return Err(invalid_type(format!("{at}.{key} must be {kind}")));
        }
    }
    Ok(())
}

/// A child's or a draft's model that says nothing (null, `""`) is left out, as the run's own is.
fn leave_out_unset(definition: &mut Value, member: &str) {
    if definition.get(member).is_some_and(unset_model) {
        if let Some(object) = definition.as_object_mut() {
            object.remove(member);
        }
    }
}

/// What a run refuses of the definition of an agent before any model call, in the run's words: the one check of
/// every place that describes an agent without running it. Returns the prepared definition.
pub(super) fn checked_agent(agent: &Value, host_model: bool) -> Result<Value, String> {
    super::validate_shared_agent_options(agent)?;
    super::raise_tool_errors(agent)?;
    let prepared = prepare_agent_request_for(agent, host_model)?;
    // What a run would refuse by its form is refused here too.
    crate::engine::request_members::check(&prepared).map_err(super::refused_member)?;
    crate::engine::subagents::run_delegation_state(
        super::resolved_agent_name(agent),
        agent.get("delegation"),
        agent.get("max_depth").and_then(Value::as_i64),
    )
    .map_err(|refusal| super::delegation_refusal_error(&refusal))?;
    let config = super::engine_config(&prepared, host_model);
    if let Some(error) = config.request_config_error.clone() {
        return Err(super::refused_member(error));
    }
    config
        .refused_members()
        .and_then(|()| config.refused_output_schema())
        .map_err(|error| super::typed_runner_error_text(&error))?;
    // What a run refuses of its own model's configuration. A host model provider's options are its own.
    if !host_model {
        if let Some(model) = prepared.get("model").filter(|model| model.is_object()) {
            super::refuse_model_config(model)?;
        }
    }
    // The draft's and the sub-agents' models.
    make_subagent_models(&prepared, config.model_timeout).map_err(super::caller_mistake)?;
    refuse_nested_models(
        &prepared,
        config.speculative_draft_model.as_deref(),
        config.model_timeout,
    )?;
    if let Some(tools) = agent.get("tools").and_then(Value::as_array) {
        super::validate_unique_tool_names(tools)?;
    }
    Ok(prepared)
}

/// The model configurations of the sub-agent definitions of `definition`, at any depth. Rust serves each of them.
pub(super) fn subagent_model_members(definition: &mut Value, at: &str) -> Result<(), String> {
    leave_out_unset(definition, "model");
    if let Some(model) = definition.get_mut("model") {
        child_model_members(&format!("{at}.model"), model)?;
    }
    if let Some(Value::Array(children)) = definition.get_mut("subagents") {
        for (index, child) in children.iter_mut().enumerate() {
            subagent_model_members(child, &format!("{at}.subagents[{index}]"))?;
        }
    }
    Ok(())
}

/// Refuses a draft model or a sub-agent's model, at any depth, that can never succeed for its provider, under the code
/// and text of the run's own. Called after the run's own model is judged; what a model's construction refuses is
/// refused before that.
pub(super) fn refuse_nested_models(
    definition: &Value,
    draft: Option<&dyn crate::models::ModelBackend>,
    run_timeout: Option<f64>,
) -> Result<(), String> {
    let refuse = |model: &dyn crate::models::ModelBackend| {
        model
            .never_succeeds()
            .map_or(Ok(()), |error| Err(super::configuration_failure(error)))
    };
    if let Some(draft) = draft {
        refuse(draft)?;
    }
    let children = definition.get("subagents").and_then(Value::as_array);
    for child in children.into_iter().flatten() {
        if let Some(model) = child.get("model").filter(|model| !unset_model(model)) {
            let built = crate::engine::speculative::draft_model(model, run_timeout)
                .map_err(super::caller_mistake)?;
            refuse(built.as_ref())?;
        }
        refuse_nested_models(child, None, run_timeout)?;
    }
    Ok(())
}

/// Make the models of the sub-agents under `definition`, as a run makes them: what a run would refuse of one is
/// refused here. `run_timeout` is the run's model's.
pub(super) fn make_subagent_models(
    definition: &Value,
    run_timeout: Option<f64>,
) -> Result<(), String> {
    let children = definition.get("subagents").and_then(Value::as_array);
    for child in children.into_iter().flatten() {
        let model = child.get("model");
        if let Some(model) = model.filter(|model| !unset_model(model)) {
            // one code at every way in: what only the model layer refuses is the caller's too
            crate::engine::speculative::draft_model(model, run_timeout)
                .map_err(super::caller_mistake)?;
        }
        make_subagent_models(child, run_timeout)?;
    }
    Ok(())
}

/// [`prepare_agent_request`] for a run whose model a host function may serve (`host_model`): the model
/// configuration is then that function's options, whose keys are its own.
pub(crate) fn prepare_agent_request_for(
    request: &Value,
    host_model: bool,
) -> Result<Value, String> {
    let Some(members) = request.as_object() else {
        return Ok(request.clone());
    };
    // A tool list that is no list; an empty object of host children asks for nothing.
    for member in ["tools", "host_subagents"] {
        let nothing = |value: &Value| member == "host_subagents" && *value == serde_json::json!({});
        if present(request, member) && !request[member].is_array() && !nothing(&request[member]) {
            return Err(super::invalid_type(format!("{member} must be an array")));
        }
    }
    for (removed, replacement) in REMOVED_MEMBERS {
        if members.contains_key(*removed) {
            return Err(invalid_argument(format!(
                "'{removed}' was renamed: use '{replacement}'"
            )));
        }
    }
    for host in HOST_MEMBERS {
        if present(request, host) {
            return Err(invalid_argument(format!(
                "'{host}' is a host function: it is registered with the host, never sent in the request"
            )));
        }
    }
    super::request_walk::agent_values(request, true)?;
    if members
        .get("model")
        .is_some_and(|model| !model.is_null() && !model.is_string())
    {
        return Err(invalid_type(
            "model must be a string ('provider:name' or a model name); use model_config for a configuration object",
        ));
    }
    // (some SDKs leave an empty text out and the others send it: an empty model is not given)
    let model_given = request
        .get("model")
        .is_some_and(|model| !unset_model(model));
    if model_given && present(request, "model_config") {
        return Err(invalid_argument(
            "model and model_config were both given: use model (a string) or model_config (the full configuration), not both",
        ));
    }
    let skill_paths_given = members
        .get("skill_paths")
        .and_then(Value::as_array)
        .is_some_and(|paths| !paths.is_empty());
    if skill_paths_given && present(request, "skill_catalog_handle") {
        return Err(invalid_argument(
            "skill_paths and skill_catalog_handle were both given: use skills (an object) or skill_paths (directories), not both",
        ));
    }
    let mut definition = AgentRunRequest::parse(request)?;
    let named = definition.definition.model.take();
    let configuration = match (
        named.filter(|name| !name.is_empty()),
        definition.definition.model_config.take(),
    ) {
        (Some(model), _) => Some(model_configuration(&model)?),
        (None, Some(config)) => Some(config),
        (None, None) => None,
    };
    let mut prepared = definition.into_value();
    let configuration = match configuration {
        Some(mut configuration) => {
            let path = "request.model_config";
            model_config_members("agent.run", path, &mut configuration, !host_model)?;
            Some(configuration)
        }
        None => None,
    };
    leave_out_unset(&mut prepared, "speculative_draft_model");
    if let Some(draft) = prepared.get_mut("speculative_draft_model") {
        draft_model_members(draft)?;
    }
    // Only the sub-agents: the run's own `model` is not set yet.
    if let Some(Value::Array(children)) = prepared.get_mut("subagents") {
        for (index, child) in children.iter_mut().enumerate() {
            subagent_model_members(child, &format!("request.subagents[{index}]"))?;
        }
    }
    if let (Some(object), Some(configuration)) = (prepared.as_object_mut(), configuration) {
        // The run's own member for the resolved model is `model` (an object from here on).
        object.insert("model".into(), configuration);
    }
    for list in ["tools", "workflows"] {
        if let Some(items) = prepared.get_mut(list).and_then(Value::as_array_mut) {
            for (index, item) in items.iter_mut().enumerate() {
                expand_tool_parameters(item, &format!("{list}[{index}]"))?;
            }
        }
    }
    Ok(prepared)
}

/// The model configuration of a request with the members `model` (a string) and `model_config` (the full form): refused together,
/// refused when `model` is not a string. `None` when neither is given. Used by `agent.run` and `model.generate`.
pub(crate) fn resolve_model_members(request: &Value) -> Result<Option<Value>, String> {
    if request
        .get("model")
        .is_some_and(|model| !model.is_null() && !model.is_string())
    {
        return Err(invalid_type(
            "model must be a string ('provider:name' or a model name); use model_config for a configuration object",
        ));
    }
    match (
        request.get("model").and_then(Value::as_str),
        request.get("model_config").filter(|config| !config.is_null()),
    ) {
        (Some(_), Some(_)) => Err(invalid_argument(
            "model and model_config were both given: use model (a string) or model_config (the full configuration), not both",
        )),
        (Some(model), None) => model_configuration(model).map(Some),
        (None, Some(config)) => {
            let mut config = config.clone();
            let path = "request.model_config";
            model_config_members("model.generate", path, &mut config, true)?;
            Ok(Some(config))
        }
        (None, None) => Ok(None),
    }
}

/// The model configuration a `model` string names: `provider:name` carries its provider, a bare name leaves the provider to be
/// inferred from the name and the endpoint when the model runs.
pub(super) fn model_configuration(model: &str) -> Result<Value, String> {
    let (provider, name) =
        crate::models::config::parse_model_string(model, None).map_err(invalid_argument)?;
    if name.len() == model.len() {
        Ok(json!({ "name": model }))
    } else {
        Ok(json!({ "name": name, "provider": provider }))
    }
}

/// Expand the parameters of a tool descriptor into one JSON Schema in `parameters` (the member the run reads):
///
/// * `parameters` as a string is the short form `"city: string, days: integer?"` (an unknown type is `invalid_argument`);
/// * `schema` is a full JSON Schema object and takes the place of `parameters` (giving both a non-empty short form and a schema
///   is `invalid_argument`);
/// * `parameters` as an object is a JSON Schema already expanded (what Rust's own tool lists carry); an object of type names
///   (`{"city": "string"}`, the object short form 0.1.8 had) is refused.
///
/// A descriptor without either keeps none (Rust fills the empty schema). The function is idempotent.
pub(crate) fn expand_tool_parameters(descriptor: &mut Value, position: &str) -> Result<(), String> {
    let Some(object) = descriptor.as_object_mut() else {
        return Ok(());
    };
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let label = match &name {
        Some(name) => format!("tool '{name}'"),
        None => position.to_owned(),
    };
    let schema = match object.remove("schema") {
        None | Some(Value::Null) => None,
        Some(schema @ Value::Object(_)) => Some(schema),
        Some(_) => {
            return Err(invalid_type(format!(
                "{label}: schema must be a JSON Schema object"
            )))
        }
    };
    let parameters = object.remove("parameters").filter(|value| !value.is_null());
    let expanded = match (parameters, schema) {
        (Some(Value::String(text)), schema) => {
            if text.trim().is_empty() {
                schema
            } else if schema.is_some() {
                return Err(invalid_argument(format!(
                    "{label}: give parameters (the short form) or schema (a JSON Schema), not both"
                )));
            } else {
                Some(
                    ish_data_plane::schema::parameters_from_short_form(&text)
                        .map_err(|error| invalid_argument(format!("{label}: {error}")))?,
                )
            }
        }
        (Some(Value::Object(schema_members)), None) => {
            let is_schema = [
                "type",
                "properties",
                "$schema",
                "$ref",
                "anyOf",
                "oneOf",
                "allOf",
            ]
            .iter()
            .any(|keyword| schema_members.contains_key(*keyword));
            if !is_schema
                && !schema_members.is_empty()
                && schema_members.values().all(Value::is_string)
            {
                return Err(invalid_argument(format!(
                    "{label}: parameters is a string such as \"city: string, days: integer?\"; a full JSON Schema goes in schema"
                )));
            }
            Some(Value::Object(schema_members))
        }
        (Some(Value::Object(_)), Some(_)) => {
            return Err(invalid_argument(format!(
                "{label}: give parameters or schema, not both"
            )))
        }
        (Some(other), _) => {
            return Err(invalid_type(format!(
                "{label}: parameters must be a string, got {}",
                super::c_api::json_type_name(&other)
            )))
        }
        (None, schema) => schema,
    };
    if let Some(expanded) = expanded {
        object.insert("parameters".into(), expanded);
    }
    Ok(())
}

/// The operations whose response lists tool descriptors that a host passes on to `agent.run` (`tools`).
const DESCRIPTOR_PRODUCERS: &[&str] = &[
    "context.agent_tools",
    "memory.agent_tools",
    "sandbox.tools",
    "plan.agent_tools",
    "plan.markdown",
    "events.agent_tools",
    "web.tools",
    "mcp.transport.agent_tools",
    "mcp.client.tools",
    "skills.agent_tools",
    "async_fleet.tool_definitions",
    "async_job.tool_definitions",
    "tool.from_descriptors",
];

/// Every descriptor Rust hands out carries its full JSON Schema in `schema` (rule 13): `parameters` is the short form a caller
/// writes, never an object. A descriptor from any of [`DESCRIPTOR_PRODUCERS`] is therefore accepted by `agent.run` as it is.
pub(crate) fn tool_descriptors_carry_schema(operation: &str, data: &mut Value) {
    if !DESCRIPTOR_PRODUCERS.contains(&operation) {
        return;
    }
    let Some(tools) = data.get_mut("tools").and_then(Value::as_array_mut) else {
        return;
    };
    for tool in tools.iter_mut().filter_map(Value::as_object_mut) {
        if matches!(tool.get("parameters"), Some(Value::Object(_))) {
            if let Some(schema) = tool.remove("parameters") {
                tool.insert("schema".into(), schema);
            }
        }
    }
}

/// What one run creates for its string members, released when the run ends (when this value is dropped).
#[derive(Default)]
pub(crate) struct RunResources {
    handles: Vec<String>,
}

/// Split a command line into its words: whitespace separates, single or double quotes group, a backslash escapes outside single quotes.
pub(super) fn command_words(line: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut quote: Option<char> = None;
    let mut characters = line.chars();
    while let Some(character) = characters.next() {
        match (quote, character) {
            (Some(open), close) if open == close => quote = None,
            (Some('"'), '\\') | (None, '\\') => {
                current.push(characters.next().ok_or_else(|| {
                    crate::ffi::invalid_argument("a command line must not end in a backslash")
                })?);
                started = true;
            }
            (Some(_), other) => current.push(other),
            (None, '\'' | '"') => {
                quote = Some(character);
                started = true;
            }
            (None, space) if space.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            (None, other) => {
                current.push(other);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return Err("a command line has an unterminated quote".to_string());
    }
    if started {
        words.push(current);
    }
    Ok(words)
}

/// The member of a prepared request that holds what [`RunResources::acquire`] left out of the agent's
/// skills; the plan of the run adds it to the run's warnings.
pub(super) const SKILL_WARNINGS: &str = "skill_warnings";

impl RunResources {
    /// Create what the string members of `request` ask for and put the handles in the request: `skill_paths` becomes a skill
    /// catalog (`skill_catalog_handle`), each of `mcp_servers` a started MCP transport (added to `mcp_client_handles`). On an error
    /// everything created so far is released.
    pub(crate) fn acquire(request: &mut Value) -> Result<Self, String> {
        let mut resources = Self::default();
        let Some(object) = request.as_object_mut() else {
            return Ok(resources);
        };
        // Rust's own words to the run, never the caller's.
        object.remove(SKILL_WARNINGS);
        let mut left_out = Vec::new();
        let paths: Vec<String> = match object.remove("skill_paths") {
            Some(Value::Array(paths)) => paths
                .into_iter()
                .map(|path| match path {
                    Value::String(path) if !path.trim().is_empty() => Ok(path),
                    _ => Err(invalid_argument(
                        "skill_paths entries must be non-empty strings",
                    )),
                })
                .collect::<Result<_, _>>()?,
            _ => Vec::new(),
        };
        if !paths.is_empty() {
            let created = operation_data("skills.create", json!({}))?;
            let handle = created["handle"].as_str().unwrap_or("").to_string();
            resources.handles.push(handle.clone());
            for path in paths {
                let data = operation_data(
                    "skills.add_search_path",
                    json!({"handle": handle, "path": path}),
                )?;
                let diagnostics: Vec<(String, String)> =
                    serde_json::from_value(data["diagnostics"].clone())
                        .map_err(|error| error.to_string())?;
                left_out.extend(crate::engine::presets::skill_warnings(&diagnostics));
            }
            object.insert("skill_catalog_handle".into(), Value::String(handle));
        }
        resources.acquire_workspace(request, &mut left_out)?;
        if !left_out.is_empty() {
            request[SKILL_WARNINGS] = json!(left_out);
        }
        let Some(object) = request.as_object_mut() else {
            return Ok(resources);
        };
        let servers: Vec<String> = match object.remove("mcp_servers") {
            Some(Value::Array(servers)) => servers
                .into_iter()
                .map(|server| match server {
                    Value::String(server) if !server.trim().is_empty() => Ok(server),
                    _ => Err(invalid_argument(
                        "mcp_servers entries must be non-empty strings",
                    )),
                })
                .collect::<Result<_, _>>()?,
            _ => Vec::new(),
        };
        let mut started = Vec::new();
        for server in servers {
            let server = server.trim();
            let lowered = server.to_ascii_lowercase();
            let data = if lowered.starts_with("http://") || lowered.starts_with("https://") {
                operation_data("mcp.transport.start_http", json!({"url": server}))?
            } else {
                let command = command_words(server).map_err(invalid_argument)?;
                operation_data("mcp.transport.start_stdio", json!({"command": command}))?
            };
            let handle = data["handle"].as_str().unwrap_or("").to_string();
            resources.handles.push(handle.clone());
            started.push(Value::String(handle));
        }
        if !started.is_empty() {
            let handles = object
                .entry("mcp_client_handles")
                .or_insert_with(|| json!([]));
            match handles.as_array_mut() {
                Some(handles) => handles.extend(started),
                None => *handles = Value::Array(started),
            }
        }
        Ok(resources)
    }

    /// What the preset and the toggles add for one run: under `coding` a sandbox on the current folder when the agent takes
    /// none, and for `tool_toggles.planner`, `.context` and `.skills` a plan, a context store and a catalog of the workspace's
    /// skill folders when the agent takes no such object. Read-only mode refuses the three (the run's warnings name them).
    fn acquire_workspace(
        &mut self,
        request: &mut Value,
        left_out: &mut Vec<crate::types::Warning>,
    ) -> Result<(), String> {
        use crate::engine::presets::ToolToggles;
        let registry = super::global_registry();
        let mut create = |operation: &str, payload: Value| -> Result<Value, String> {
            let handle = operation_data(operation, payload)?["handle"].clone();
            self.handles.extend(handle.as_str().map(str::to_string));
            Ok(handle)
        };
        if request.get("preset").and_then(Value::as_str) == Some("coding")
            && super::agent_request::workspace_sandbox(request).is_none()
        {
            request["sandbox_handle"] = create("sandbox.create", json!({"root_dir": "."}))?;
        }
        let toggles = ToolToggles::from_json(request.get("tool_toggles"));
        if super::agent_request::read_only_run(request, registry) {
            return Ok(());
        }
        if toggles.planner && !present(request, "plan_handle") {
            request["plan_handle"] = create("plan.create", json!({}))?;
        }
        if toggles.context && !present(request, "context_handle") {
            request["context_handle"] = create("context.create", json!({}))?;
        }
        if toggles.skills && !present(request, "skill_catalog_handle") {
            let root = super::agent_request::workspace_root(request, registry)?;
            let catalog = create("skills.create", json!({}))?;
            match root {
                super::agent_request::WorkspaceRoot::Folder(root) => {
                    let (found, warnings) =
                        crate::engine::session::features::load_workspace_skills(&root);
                    left_out.extend(warnings);
                    if let Some(catalog) = catalog.as_str().and_then(|id| registry.skills.get(id)) {
                        catalog.add_missing(&found);
                    }
                }
                super::agent_request::WorkspaceRoot::Separate(_) => {
                    return Err(super::invalid_argument(
                        "tool_toggles.skills looks for skill folders in a folder of this machine, and this agent works in a \
                         sandbox apart from it; give the agent its skills with skills or skill_paths",
                    ));
                }
            }
            request["skill_catalog_handle"] = catalog;
        }
        Ok(())
    }

    /// The handles this run created and will release.
    #[cfg(test)]
    pub(crate) fn handles(&self) -> &[String] {
        &self.handles
    }
}

impl Drop for RunResources {
    fn drop(&mut self) {
        for handle in self.handles.drain(..) {
            let _ = operation_data("handle.close", json!({ "handle": handle }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    fn schema_members(operation: &str) -> Vec<String> {
        let schemas = super::super::abi_operation_schemas();
        schemas["operations"][operation]["request_schema"]["properties"]
            .as_object()
            .expect("request properties")
            .keys()
            .cloned()
            .collect()
    }

    #[test]
    fn a_failed_run_resource_keeps_its_code_and_details() {
        for server in ["ish-no-such-mcp-server", "http://[not-a-url"] {
            let (operation, payload) = if server.starts_with("http") {
                ("mcp.transport.start_http", json!({"url": server}))
            } else {
                ("mcp.transport.start_stdio", json!({"command": [server]}))
            };
            let direct: Value = serde_json::from_str(&crate::ffi::ish_invoke_json(
                operation,
                &payload.to_string(),
            ))
            .unwrap();
            assert!(direct["code"].is_string(), "{direct}");
            let mut request = json!({"mcp_servers": [server]});
            let error = RunResources::acquire(&mut request).map(|_| ()).unwrap_err();
            let acquired = super::super::error_envelope(error);
            assert_eq!(acquired["code"], direct["code"], "{acquired}");
            assert_eq!(acquired["details"], direct["details"], "{acquired}");
        }
    }

    #[test]
    fn the_structs_and_the_published_schema_name_the_same_members() {
        let mut from_structs: Vec<String> = AgentDefinition::MEMBERS
            .iter()
            .chain(AgentRunRequest::PER_RUN_MEMBERS)
            .map(|member| (*member).to_string())
            .collect();
        from_structs.sort();
        let mut published = schema_members("agent.run");
        published.sort();
        assert_eq!(from_structs, published);
        // A member is either part of the definition or per run, never both.
        for member in AgentRunRequest::PER_RUN_MEMBERS {
            assert!(!AgentDefinition::MEMBERS.contains(member), "{member}");
        }
        // Every host member is a definition member the schema marks `x-ish-host`.
        let schemas = super::super::abi_operation_schemas();
        let properties = &schemas["operations"]["agent.run"]["request_schema"]["properties"];
        for host in HOST_MEMBERS {
            assert!(AgentDefinition::MEMBERS.contains(host), "{host}");
            assert_eq!(properties[*host]["x-ish-host"], json!(true), "{host}");
        }
        let marked: Vec<&String> = properties
            .as_object()
            .unwrap()
            .iter()
            .filter(|(_, schema)| schema.get("x-ish-host").is_some())
            .map(|(name, _)| name)
            .collect();
        assert_eq!(marked.len(), HOST_MEMBERS.len(), "{marked:?}");
    }

    #[test]
    fn the_definition_is_flattened_into_the_run_request_and_round_trips() {
        let request = json!({
            "name": "assistant", "model": "openai:gpt-4o", "instructions": "Be brief.",
            "user_prompt": "hi", "stream_handle": "agent_stream_1", "max_turns": 3,
            "memory_handle": "memory_1", "web": true, "future_member": {"kept": true}
        });
        let parsed = AgentRunRequest::parse(&request).unwrap();
        assert_eq!(parsed.definition.name.as_deref(), Some("assistant"));
        assert_eq!(parsed.user_prompt.as_deref(), Some("hi"));
        assert!(parsed.definition.web);
        assert_eq!(
            parsed.definition.extra["future_member"],
            json!({"kept": true})
        );
        assert_eq!(parsed.into_value(), request);
        // Null and absent are the same; nothing null is written back.
        let parsed = AgentRunRequest::parse(&json!({"tools": null, "web": null})).unwrap();
        assert_eq!(parsed.into_value(), json!({}));
        let parsed = AgentRunRequest::parse(&json!({"name": null, "model": null})).unwrap();
        assert_eq!(parsed.into_value(), json!({}));
    }

    #[test]
    fn the_removed_names_and_host_functions_are_refused() {
        for (removed, replacement) in [("agent_name", "name"), ("system_prompt", "instructions")] {
            let error = prepare_agent_request(&json!({ removed: "x" })).unwrap_err();
            assert!(
                error.contains(removed) && error.contains(replacement),
                "{error}"
            );
        }
        for host in HOST_MEMBERS {
            let error = prepare_agent_request(&json!({ *host: "fn" })).unwrap_err();
            assert!(error.contains("host function"), "{error}");
            // Null is absent.
            assert!(prepare_agent_request(&json!({ *host: null })).is_ok());
        }
    }

    #[test]
    fn model_is_a_string_and_model_config_the_full_form_never_both() {
        let prepared = prepare_agent_request(&json!({"model": "anthropic:claude-sonnet"})).unwrap();
        assert_eq!(
            prepared["model"],
            json!({"name": "claude-sonnet", "provider": "anthropic"})
        );
        let prepared = prepare_agent_request(&json!({"model": "gpt-4o-mini"})).unwrap();
        assert_eq!(prepared["model"], json!({"name": "gpt-4o-mini"}));
        let prepared =
            prepare_agent_request(&json!({"model_config": {"name": "m", "temperature": 0.1}}))
                .unwrap();
        assert_eq!(prepared["model"], json!({"name": "m", "temperature": 0.1}));
        assert!(prepared.get("model_config").is_none());
        let both =
            prepare_agent_request(&json!({"model": "gpt-4o", "model_config": {}})).unwrap_err();
        assert!(both.contains("both"), "{both}");
        assert!(
            both.starts_with(super::super::INVALID_ARGUMENT_PREFIX),
            "{both}"
        );
        let object = prepare_agent_request(&json!({"model": {"name": "m"}})).unwrap_err();
        assert!(object.contains("model_config"), "{object}");
        let unknown = prepare_agent_request(&json!({"model": "openai:"})).unwrap_err();
        assert!(
            unknown.contains("names a provider but no model"),
            "{unknown}"
        );
    }

    #[test]
    fn skills_and_skill_paths_are_two_members_not_a_union() {
        let error = prepare_agent_request(
            &json!({"skill_paths": ["./skills"], "skill_catalog_handle": "skills_1"}),
        )
        .unwrap_err();
        assert!(
            error.contains("skill_paths") && error.contains("both"),
            "{error}"
        );
        assert!(prepare_agent_request(
            &json!({"skill_paths": [], "skill_catalog_handle": "skills_1"})
        )
        .is_ok());
    }

    #[test]
    fn tool_parameters_expand_wherever_a_descriptor_enters() {
        let prepared = prepare_agent_request(&json!({
            "tools": [
                {"name": "weather", "description": "d", "parameters": "city: string, days: integer?"},
                {"name": "full", "description": "d", "parameters": "", "schema": {"type": "object", "properties": {"q": {"type": "string"}}}},
                {"name": "none", "description": "d", "parameters": ""},
                {"name": "expanded", "description": "d", "parameters": {"type": "object", "properties": {}}}
            ],
            "workflows": [{"name": "wf", "description": "d", "parameters": "id: string"}]
        }))
        .unwrap();
        let tools = prepared["tools"].as_array().unwrap();
        assert_eq!(
            tools[0]["parameters"],
            json!({"type": "object", "properties": {"city": {"type": "string"}, "days": {"type": "integer"}}, "required": ["city"]})
        );
        assert_eq!(tools[1]["parameters"]["properties"]["q"]["type"], "string");
        assert!(tools[1].get("schema").is_none());
        assert!(tools[2].get("parameters").is_none());
        assert_eq!(
            tools[3]["parameters"],
            json!({"type": "object", "properties": {}})
        );
        assert_eq!(
            prepared["workflows"][0]["parameters"]["required"],
            json!(["id"])
        );
        // The expansion is idempotent.
        assert_eq!(
            prepare_agent_request(&prepared).unwrap()["tools"],
            prepared["tools"]
        );
    }

    #[test]
    fn tool_parameters_that_cannot_be_expanded_are_typed_errors() {
        let refuse = |descriptor: Value| {
            let error = prepare_agent_request(&json!({"tools": [descriptor]})).unwrap_err();
            assert!(
                error.starts_with(super::super::INVALID_ARGUMENT_PREFIX),
                "{error}"
            );
            error
        };
        let unknown = refuse(json!({"name": "t", "parameters": "city: text"}));
        assert!(
            unknown.contains("unknown type 'text'") && unknown.contains("tool 't'"),
            "{unknown}"
        );
        let both =
            refuse(json!({"name": "t", "parameters": "a: string", "schema": {"type": "object"}}));
        assert!(both.contains("not both"), "{both}");
        let object_form = refuse(json!({"name": "t", "parameters": {"city": "string"}}));
        assert!(object_form.contains("schema"), "{object_form}");
        let wrong =
            prepare_agent_request(&json!({"tools": [{"name": "t", "parameters": 3}]})).unwrap_err();
        assert!(wrong.contains("parameters must be a string"), "{wrong}");
    }

    #[test]
    fn command_lines_split_like_a_shell_would() {
        assert_eq!(
            command_words("npx -y mcp-server-time").unwrap(),
            ["npx", "-y", "mcp-server-time"]
        );
        assert_eq!(
            command_words(r#"python "my server.py" --flag='a b' c\ d"#).unwrap(),
            ["python", "my server.py", "--flag=a b", "c d"]
        );
        assert!(command_words("a 'b").is_err());
    }

    #[test]
    fn skill_paths_build_a_catalog_for_one_run_and_release_it() {
        let directory =
            std::env::temp_dir().join(format!("ish-skill-paths-{}", std::process::id()));
        let skill = directory.join("greeter");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: greeter\ndescription: Greets people.\n---\nSay hello.\n",
        )
        .unwrap();
        let mut request =
            json!({"skill_paths": [directory.to_string_lossy()], "instructions": "x"});
        let resources = RunResources::acquire(&mut request).unwrap();
        let handle = request["skill_catalog_handle"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(request.get("skill_paths").is_none());
        assert_eq!(resources.handles(), std::slice::from_ref(&handle));
        let listed = operation_data("skills.list", json!({"handle": handle})).unwrap();
        assert!(listed.to_string().contains("greeter"), "{listed}");
        drop(resources);
        assert!(
            operation_data("skills.list", json!({"handle": handle})).is_err(),
            "the catalog is released when the run ends"
        );
        std::fs::remove_dir_all(&directory).ok();
    }

    #[cfg(unix)]
    #[test]
    fn the_skills_toggle_offers_no_skill_a_link_takes_from_outside_the_workspace() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("workspace");
        let skill = |folder: std::path::PathBuf, name: &str| {
            std::fs::create_dir_all(&folder).unwrap();
            let text = format!("---\nname: {name}\n---\ntext");
            std::fs::write(folder.join("SKILL.md"), text).unwrap();
        };
        skill(workspace.join("library/near-one"), "near-one");
        skill(directory.path().join("elsewhere/far-one"), "far-one");
        let skills = workspace.join("skills");
        std::fs::create_dir_all(&skills).unwrap();
        std::os::unix::fs::symlink("../library/near-one", skills.join("near-one")).unwrap();
        std::os::unix::fs::symlink("../../elsewhere/far-one", skills.join("far-one")).unwrap();
        let sandbox = operation_data(
            "sandbox.create",
            json!({"root_dir": workspace.to_string_lossy()}),
        )
        .unwrap()["handle"]
            .clone();
        let mut request = json!({"sandbox_handle": sandbox, "tool_toggles": {"skills": true}});
        let resources = RunResources::acquire(&mut request).unwrap();
        let catalog = request["skill_catalog_handle"].clone();
        let listed = operation_data("skills.list", json!({"handle": catalog}))
            .unwrap()
            .to_string();
        assert!(listed.contains("near-one"), "{listed}");
        assert!(!listed.contains("far-one"), "{listed}");
        drop(resources);
        operation_data("handle.close", json!({"handle": sandbox})).unwrap();
    }

    #[test]
    fn a_failing_member_is_refused_and_no_later_handle_is_made() {
        let mut request =
            json!({"skill_paths": ["/definitely/not/a/skills/dir/xyz"], "mcp_servers": [""]});
        // The catalog member is refused first (no such directory): nothing is left behind.
        let error = RunResources::acquire(&mut request).map(|_| ()).unwrap_err();
        assert!(!error.is_empty());
        assert!(request.get("mcp_client_handles").is_none(), "{request}");
        // The catalog is made before the servers are looked at: when a server is refused, or does not start,
        // it is released.
        let skills = tempfile::tempdir().unwrap();
        for server in ["  ", "ish-no-such-mcp-server"] {
            let mut request = json!({"skill_paths": [skills.path()], "mcp_servers": [server]});
            assert!(RunResources::acquire(&mut request).is_err(), "{server}");
            let catalog = request["skill_catalog_handle"].clone();
            assert!(catalog.is_string(), "no catalog was made: {request}");
            let listed = operation_data("skills.list", json!({"handle": catalog}));
            assert!(
                listed.is_err(),
                "the catalog outlived the refusal: {listed:?}"
            );
        }
    }

    fn invoke(operation: &str, payload: Value) -> Value {
        serde_json::from_str(&crate::ffi::ish_invoke_json(
            operation,
            &payload.to_string(),
        ))
        .unwrap()
    }

    #[test]
    fn the_operations_that_take_descriptors_and_models_apply_the_same_rules() {
        // tool.from_descriptors parses the short form.
        let out = invoke(
            "tool.from_descriptors",
            json!({"descriptors": [{"name": "w", "description": "d", "parameters": "city: string, days: integer?"}]}),
        );
        assert_eq!(out["ok"], true, "{out}");
        assert!(out.to_string().contains("\"city\""), "{out}");
        let bad = invoke(
            "tool.from_descriptors",
            json!({"descriptors": [{"name": "w", "description": "d", "parameters": "city: text"}]}),
        );
        assert_eq!(bad["ok"], false);
        assert_eq!(bad["code"], "invalid_argument", "{bad}");
        // agent.options.validate runs the same checks as a run.
        let valid = invoke(
            "agent.options.validate",
            json!({"options": {"name": "a", "model": "openai:gpt-4o"}}),
        );
        assert_eq!(valid["data"]["name"], "a", "{valid}");
        let refused = invoke(
            "agent.options.validate",
            json!({"options": {"agent_name": "a"}}),
        );
        assert_eq!(refused["code"], "invalid_argument", "{refused}");
        // model.provider.resolve: a prefix that disagrees with an explicit provider is refused.
        let resolved = invoke(
            "model.provider.resolve",
            json!({"model": "anthropic:claude-x"}),
        );
        assert_eq!(resolved["ok"], true, "{resolved}");
        let clash = invoke(
            "model.provider.resolve",
            json!({"model": "anthropic:claude-x", "provider": "gemini"}),
        );
        assert_eq!(clash["code"], "invalid_argument", "{clash}");
    }

    /// The members a tool's calls put into the request of its operation: the fixed ones and the arguments of its
    /// schema (at `arguments_field`, only that member).
    fn collect_taken(tool: &Value, taken: &mut BTreeMap<String, BTreeSet<String>>) {
        let Some(operation) = tool["operation"].as_str() else {
            return;
        };
        let members = taken.entry(operation.to_string()).or_default();
        let keys = |value: &Value| {
            let object = value.as_object().cloned().unwrap_or_default();
            object.into_iter().map(|(key, _)| key)
        };
        members.extend(keys(&tool["base_payload"]));
        match tool["arguments_field"].as_str() {
            Some(field) => members.extend(field.split('.').next().map(str::to_owned)),
            None => members.extend(keys(&tool["schema"]["properties"])),
        }
    }

    /// A host may call a tool's operation itself, with what the tool takes: a request declares all of it, so a new
    /// tool argument cannot be forgotten. The requests that hand their members on to a tool declare nothing else.
    fn assert_declared(taken: &BTreeMap<String, BTreeSet<String>>) {
        const HANDED_ON: [(&str, &[&str]); 3] = [
            ("context.blackboard.action", &[]),
            ("context.tool_action", &[]),
            // the same arguments, nested
            ("async_fleet.tool_action", &["arguments"]),
        ];
        let mut wrong = Vec::new();
        for (operation, members) in taken {
            let declared: BTreeSet<String> =
                super::super::request_walk::declared_members(operation)
                    .into_iter()
                    .map(str::to_owned)
                    .collect();
            let missing: Vec<_> = members.difference(&declared).collect();
            if !missing.is_empty() {
                wrong.push(format!("{operation} does not declare {missing:?}"));
            }
            if let Some((_, also)) = HANDED_ON.iter().find(|(name, _)| name == operation) {
                let untaken: Vec<_> = declared
                    .difference(members)
                    .filter(|name| !also.contains(&name.as_str()))
                    .collect();
                if !untaken.is_empty() {
                    wrong.push(format!(
                        "{operation} declares what no tool takes: {untaken:?}"
                    ));
                }
            }
        }
        for (operation, _) in HANDED_ON {
            assert!(taken.contains_key(operation), "no tool runs {operation}");
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Rule 13: whatever a producer hands out is accepted by `agent.run` as it is, and the full schema sits in `schema`.
    #[test]
    fn every_tool_producer_hands_out_descriptors_agent_run_accepts() {
        let data = |operation: &str, payload: Value| -> Value {
            let out = invoke(operation, payload);
            assert_eq!(out["ok"], true, "{operation}: {out}");
            out["data"].clone()
        };
        let handle = |operation: &str| data(operation, json!({}))["handle"].clone();
        let context = handle("context.create");
        // A real skill: one SKILL.md in a temporary search path.
        let directory =
            std::env::temp_dir().join(format!("ish-producer-skills-{}", std::process::id()));
        let skill = directory.join("producer-skill");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: producer-skill\ndescription: A skill for the producer test.\n---\nDo the thing.\n",
        )
        .unwrap();
        let skills = handle("skills.create");
        data(
            "skills.add_search_path",
            json!({"handle": skills, "path": directory.to_string_lossy()}),
        );
        let memory = handle("memory.create");
        let plan = handle("plan.create");
        let events = handle("events.create");
        let sandbox = handle("sandbox.create");
        let produced = [
            ("context.agent_tools", json!({"handle": context})),
            ("skills.agent_tools", json!({"handle": skills})),
            ("memory.agent_tools", json!({"handle": memory})),
            ("plan.agent_tools", json!({"handle": plan})),
            ("plan.markdown", json!({"handle": plan})),
            ("events.agent_tools", json!({"handle": events})),
            (
                "sandbox.tools",
                json!({"handle": sandbox, "tool_toggles":
                {"ls": true, "eval_code": true, "delete": true, "grep": true, "glob": true}}),
            ),
            ("web.tools", json!({})),
            ("async_job.tool_definitions", json!({})),
            (
                "mcp.client.tools",
                json!({"result": {"tools": [{
                    "name": "echo", "description": "Echo", "inputSchema": {"type": "object", "properties": {"value": {"type": "string"}}}
                }]}}),
            ),
        ];
        // The MCP transport runs the conformance fixture server (left out locally without Python 3).
        let python = crate::ffi::test_python::python_for(
            "every_tool_producer_hands_out_descriptors_agent_run_accepts: mcp.transport.agent_tools",
        );
        let transport = python.map(|python| {
            data(
                "mcp.transport.start_stdio",
                json!({"command": crate::ffi::test_python::mcp_fixture_command(&python), "timeout": 10}),
            )["handle"]
                .clone()
        });
        // The fleet is opened into the global registry with a host that is never called.
        struct NoCalls;
        impl super::super::host_ops::HostCall for NoCalls {
            fn call(&self, _: &str, _: &Value) -> Result<Value, String> {
                Err("not called".into())
            }
        }
        let fleet = super::super::async_fleet::open_fleet(
            super::super::global_registry(),
            &json!({"subagents": ["worker"]}),
            std::sync::Arc::new(NoCalls),
            Box::new(|| {}),
        )
        .unwrap()["handle"]
            .clone();
        let produced = produced
            .into_iter()
            .chain(
                transport
                    .clone()
                    .map(|handle| ("mcp.transport.agent_tools", json!({"handle": handle}))),
            )
            .chain([("async_fleet.tool_definitions", json!({"handle": fleet}))]);
        let mut unknown = Vec::new();
        let mut taken = BTreeMap::new();
        for (operation, payload) in produced {
            let tools = data(operation, payload)["tools"].clone();
            assert!(!tools.as_array().unwrap().is_empty(), "{operation}");
            for tool in tools.as_array().unwrap() {
                assert!(
                    tool.get("schema").is_some_and(Value::is_object),
                    "{operation}: {tool}"
                );
                assert!(tool.get("parameters").is_none(), "{operation}: {tool}");
                collect_taken(tool, &mut taken);
                // a tool whose arguments go to an operation as they are is in the table of own tools
                let text = |member: &str| tool.get(member).and_then(Value::as_str);
                if let (Some(runs), None) = (text("operation"), text("arguments_field")) {
                    let name = text("name").unwrap();
                    if !super::super::own_tools::is_own(name, runs) {
                        unknown.push(format!("{operation}: {name} runs {runs}"));
                    }
                }
            }
            // agent.run takes them as its tools (the request check and the preparation both accept them).
            let request = json!({"tools": tools, "user_prompt": "p"});
            let checked = invoke(
                "agent.options.validate",
                json!({"options": {"tools": tools}}),
            );
            assert_eq!(checked["ok"], true, "{operation}: {checked}");
            let prepared = prepare_agent_request(&request).unwrap();
            for tool in prepared["tools"].as_array().unwrap() {
                assert!(tool["parameters"].is_object(), "{operation}: {tool}");
            }
        }
        assert!(unknown.is_empty(), "{unknown:#?}");
        // with a storage folder the context has the artifact tools too
        let stored = data(
            "context.agent_tools",
            json!({"handle": context, "storage_dir": directory.to_string_lossy()}),
        );
        for tool in stored["tools"].as_array().unwrap() {
            collect_taken(tool, &mut taken);
        }
        assert!(taken.contains_key("context.file.write"));
        assert_declared(&taken);
        std::fs::remove_dir_all(&directory).ok();
        if let Some(transport) = transport {
            data("handle.close", json!({"handle": transport}));
        }
        data("handle.close", json!({"handle": fleet}));
    }
}
