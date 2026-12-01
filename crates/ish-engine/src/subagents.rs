use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

use crate::{CoreRunner, ToolBackend, ToolCallError};
use async_trait::async_trait;

/// Canonical argument contract for the built-in model-facing delegation tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentTaskRequest {
    pub subagent_name: String,
    pub prompt: String,
    pub context: Option<String>,
}

/// Build the shared task-tool parameter schema from configured agents.
///
/// Legacy argument aliases remain accepted by [`normalize_task_arguments`],
/// but are deliberately omitted from the model-facing schema.
pub fn task_tool_parameters_schema(subagents: &[(String, String)]) -> Value {
    let names: Vec<String> = subagents.iter().map(|(name, _)| name.clone()).collect();
    json!({
        "type": "object",
        "properties": {
            "subagent_name": {"type": "string", "enum": names},
            "prompt": {"type": "string"},
            "context": {"type": "string"}
        },
        "required": ["subagent_name", "prompt"],
        "additionalProperties": false
    })
}

/// Normalize canonical and legacy task arguments into the cross-language form.
///
/// Python's tool callback can keep accepting historical aliases without
/// advertising its variadic `**kwargs` implementation detail to the model.
pub fn normalize_task_arguments(arguments: &Value) -> Result<SubagentTaskRequest, String> {
    let object = arguments
        .as_object()
        .ok_or_else(|| "Subagent task arguments must be a JSON object".to_string())?;

    let first_string = |keys: &[&str]| {
        keys.iter()
            .filter_map(|key| object.get(*key).and_then(Value::as_str))
            .find(|value| !value.is_empty())
            .unwrap_or("")
            .to_string()
    };
    let subagent_name = first_string(&["subagent_name", "subagent_type", "subagent"]);
    let prompt = first_string(&["prompt", "description", "task"]);
    let context = object
        .get("context")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    Ok(SubagentTaskRequest {
        subagent_name,
        prompt,
        context,
    })
}

/// Scope source data to a delegation prompt using the shared SDK contract.
/// The source list is ordered so the fallback to its last entry is stable.
pub fn prepare_task_prompt(
    prompt: &str,
    source_data: &[(String, String)],
    pass_by_reference: bool,
    subagent_instructions: &str,
) -> Value {
    let prompt_lower = prompt.to_lowercase();
    let mut relevant: Vec<(String, String)> = source_data
        .iter()
        .filter(|(key, _)| {
            let key_lower = key.to_lowercase();
            prompt_lower.contains(&key_lower)
                || key_lower
                    .split('_')
                    .any(|word| word.len() > 3 && prompt_lower.contains(word))
        })
        .cloned()
        .collect();
    if relevant.is_empty() {
        if let Some(last) = source_data.last() {
            relevant.push(last.clone());
        }
    }

    if relevant.is_empty() {
        return json!({"prompt": prompt, "source_data": {}});
    }

    let relevant_keys: Vec<&str> = relevant.iter().map(|(key, _)| key.as_str()).collect();
    if pass_by_reference {
        let has_reference_note = prompt.contains("[Context Reference]");
        let mut display_keys = relevant_keys.clone();
        display_keys.sort_unstable();
        let display_keys = display_keys
            .iter()
            .map(|key| format!("'{key}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let prepared = if has_reference_note {
            prompt.to_string()
        } else {
            format!(
                "{prompt}\n\n[Context Reference]: Relevant source data is stored in shared context keys ({}). Use `read_context(key)` or `$SOURCE_DATA:<key>` to access payload if needed.",
                display_keys
            )
        };
        return json!({
            "prompt": prepared,
            "source_data": source_data_object(&relevant),
            "context_keys": relevant_keys,
        });
    }

    let mut missing = Vec::new();
    for (key, value) in &relevant {
        let referenced = [
            format!("$SOURCE_DATA:{key}"),
            "$SOURCE_DATA".into(),
            "$DATA:".into(),
        ]
        .iter()
        .any(|marker| prompt.contains(marker) || subagent_instructions.contains(marker));
        if !referenced {
            let block = format!("[Source Data — {key}]\n{value}");
            if !prompt.contains(&block) {
                missing.push(block);
            }
        }
    }
    let prepared = if missing.is_empty() {
        prompt.to_string()
    } else {
        format!("{prompt}\n\n{}", missing.join("\n\n"))
    };
    json!({
        "prompt": prepared,
        "source_data": source_data_object(&relevant),
        "context_keys": relevant_keys,
    })
}

fn source_data_object(items: &[(String, String)]) -> Value {
    let mut object = serde_json::Map::new();
    for (key, value) in items {
        object.insert(key.clone(), Value::String(value.clone()));
    }
    Value::Object(object)
}

/// Apply the shared recursive-delegation guard without owning host async state.
pub fn check_recursion_guard(
    target_agent: &str,
    depth: i64,
    chain: &[String],
    max_depth: i64,
) -> Value {
    let next_depth = depth.saturating_add(1);
    let mut next_chain = chain.to_vec();
    next_chain.push(target_agent.to_string());
    let reason = if chain.iter().any(|agent| agent == target_agent) {
        Some("cycle")
    } else if depth >= max_depth {
        Some("depth")
    } else {
        None
    };
    json!({
        "allowed": reason.is_none(),
        "reason": reason,
        "depth": next_depth,
        "max_depth": max_depth,
        "chain": if reason == Some("cycle") { chain.to_vec() } else { next_chain },
    })
}

/// A child runner exposed through the shared model-facing `task` tool.
pub struct SubagentChild {
    pub name: String,
    pub description: String,
    pub instructions: String,
    pub runner: Arc<CoreRunner>,
    pub pass_by_reference: bool,
    pub return_direct: bool,
    pub max_depth: i64,
}

/// Rust-owned synchronous delegation orchestration. Language bindings provide
/// child definitions and tool callbacks; normalization, context scoping,
/// recursion checks, and nested execution stay in the common engine.
pub struct SubagentDispatchTool {
    children: HashMap<String, SubagentChild>,
    description: String,
    schema: Value,
    depth: i64,
    chain: Vec<String>,
}

impl SubagentDispatchTool {
    pub fn new(
        children: Vec<SubagentChild>,
        depth: i64,
        chain: Vec<String>,
    ) -> Result<Self, String> {
        if children.is_empty() {
            return Err("Subagent dispatch requires at least one child".into());
        }
        let mut descriptions = Vec::with_capacity(children.len());
        let mut by_name = HashMap::with_capacity(children.len());
        for child in children {
            if child.name.trim().is_empty() {
                return Err("Subagent names must not be empty".into());
            }
            if by_name.contains_key(&child.name) {
                return Err(format!("Duplicate subagent name: {}", child.name));
            }
            descriptions.push((child.name.clone(), child.description.clone()));
            by_name.insert(child.name.clone(), child);
        }
        descriptions.sort_by(|left, right| left.0.cmp(&right.0));
        let names = descriptions
            .iter()
            .map(|(name, _)| format!("'{name}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let directory = descriptions
            .iter()
            .map(|(name, description)| format!("- {name}: {description}"))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(Self {
            children: by_name,
            description: format!(
                "Delegate a focused task to one of these subagents: {names}.\n{directory}"
            ),
            schema: task_tool_parameters_schema(&descriptions),
            depth,
            chain,
        })
    }

    async fn execute(
        &self,
        arguments: Value,
        source_data: &HashMap<String, String>,
        cancellation: Option<&tokio_util::sync::CancellationToken>,
        trace_id: Option<&str>,
        parent_span_id: Option<&str>,
    ) -> Result<String, String> {
        let request = normalize_task_arguments(&arguments)?;
        let Some(child) = self.children.get(&request.subagent_name) else {
            let mut available = self.children.keys().cloned().collect::<Vec<_>>();
            available.sort();
            return Err(format!(
                "Unknown subagent '{}'. Available: {}",
                request.subagent_name,
                available.join(", ")
            ));
        };
        let guard = check_recursion_guard(&child.name, self.depth, &self.chain, child.max_depth);
        if !guard["allowed"].as_bool().unwrap_or(false) {
            let chain = guard["chain"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" -> ");
            let reason = guard["reason"].as_str().unwrap_or("depth");
            return Err(if reason == "cycle" {
                format!("Circular subagent delegation detected: {chain}")
            } else {
                format!(
                    "Subagent recursion depth {} exceeded max_depth={}. Delegation chain: {chain}",
                    guard["depth"].as_i64().unwrap_or(self.depth + 1),
                    child.max_depth
                )
            });
        }

        let mut prompt = request.prompt;
        if let Some(context) = request.context.filter(|value| !value.is_empty()) {
            prompt.push_str("\n\n[Context Data]:\n");
            prompt.push_str(&context);
        }
        let mut ordered_source = source_data.iter().collect::<Vec<_>>();
        ordered_source.sort_by(|left, right| left.0.cmp(right.0));
        let source_items = ordered_source
            .into_iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect::<Vec<_>>();
        let prepared = prepare_task_prompt(
            &prompt,
            &source_items,
            child.pass_by_reference,
            &child.instructions,
        );
        let prompt = prepared["prompt"].as_str().unwrap_or(&prompt).to_string();
        let inherited = prepared["source_data"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_string())))
            .collect::<HashMap<_, _>>();
        let run_id = format!("subagent_{}", uuid::Uuid::new_v4().simple());
        let result = child
            .runner
            .run_with_source_data_parented_cancellable(
                trace_id.unwrap_or(&run_id).to_string(),
                Some(child.instructions.clone()),
                prompt,
                inherited,
                cancellation.cloned(),
                trace_id.map(str::to_string),
                parent_span_id.map(str::to_string),
            )
            .await?;
        Ok(result.content)
    }
}

/// Build a nested Rust-owned subagent dispatcher from the portable JSON
/// contract accepted by every SDK. Tool implementations are shared by Arc,
/// while each child receives its own runner configuration and tool allowlist.
#[allow(clippy::too_many_arguments)] // Keep parsed parent and inherited dispatch state explicit.
pub fn build_dispatch_tool(
    definitions: &Value,
    model: &Arc<dyn crate::ModelBackend>,
    available_tools: &[Arc<dyn ToolBackend>],
    parent_config: &crate::RunnerConfig,
    depth: i64,
    chain: Vec<String>,
    inherited_max_depth: i64,
    inherited_pass_by_reference: bool,
    config_depth: usize,
) -> Result<Option<Arc<dyn ToolBackend>>, String> {
    let definitions = definitions
        .as_array()
        .ok_or("subagents must be an array of child-agent definitions")?;
    if definitions.is_empty() {
        return Ok(None);
    }
    if config_depth > 32 {
        return Err("Subagent configuration nesting exceeds 32 levels".into());
    }

    let mut children = Vec::with_capacity(definitions.len());
    let mut names = std::collections::HashSet::new();
    for definition in definitions {
        let name = definition
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
            .ok_or("Each subagent definition requires a non-empty name")?;
        if !names.insert(name.to_string()) {
            return Err(format!("Duplicate subagent name: {name}"));
        }
        let description = definition
            .get("description")
            .and_then(Value::as_str)
            .filter(|description| !description.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Subagent {name}"));
        let mut instructions = definition
            .get("instructions")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if let Some(nested) = definition.get("subagents").and_then(Value::as_array) {
            let nested_descriptions = nested
                .iter()
                .filter_map(|child| {
                    let child_name = child.get("name")?.as_str()?;
                    let child_description = child
                        .get("description")
                        .and_then(Value::as_str)
                        .filter(|description| !description.trim().is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("Subagent {child_name}"));
                    Some((child_name.to_string(), child_description))
                })
                .collect::<Vec<_>>();
            if !nested_descriptions.is_empty() {
                instructions =
                    crate::assemble_system_prompt(&instructions, &nested_descriptions, &[], None);
            }
        }
        let max_turns = match definition.get("max_turns") {
            None => parent_config.max_turns,
            Some(value) => {
                let turns = value.as_u64().ok_or_else(|| {
                    format!("Subagent '{name}' max_turns must be a positive integer")
                })?;
                if turns == 0 {
                    return Err(format!(
                        "Subagent '{name}' max_turns must be a positive integer"
                    ));
                }
                turns.clamp(1, 256) as usize
            }
        };
        let selected = definition
            .get("tools")
            .map(|tools| {
                let values = tools
                    .as_array()
                    .ok_or_else(|| format!("Subagent '{name}' tools must be an array of names"))?;
                values
                    .iter()
                    .map(|value| {
                        value
                            .as_str()
                            .map(str::to_owned)
                            .ok_or_else(|| format!("Subagent '{name}' tool names must be strings"))
                    })
                    .collect::<Result<std::collections::HashSet<_>, _>>()
            })
            .transpose()?;
        if let Some(selected) = &selected {
            for tool_name in selected {
                if tool_name == "task" {
                    return Err(format!(
                        "Subagent '{name}' cannot use 'task' as a regular tool"
                    ));
                }
                if !available_tools.iter().any(|tool| {
                    tool.name() == tool_name && tool.exposed_to_model() && tool.available_to_model()
                }) {
                    return Err(format!(
                        "Subagent '{name}' references unknown tool '{tool_name}'"
                    ));
                }
            }
        }
        let mut child_tools = available_tools
            .iter()
            .filter(|tool| {
                tool.exposed_to_model()
                    && tool.available_to_model()
                    && selected
                        .as_ref()
                        .map_or(tool.name() != "task", |names| names.contains(tool.name()))
            })
            .cloned()
            .collect::<Vec<_>>();

        let mut config = parent_config.clone();
        config.agent_name = name.to_string();
        config.max_turns = max_turns;
        // The child inherits the shared ContextStore, but its publication
        // exclusions must describe its own dispatcher, not its parent's.
        config.context_publish_excluded_tools = definition
            .get("subagents")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|child| child.get("name").and_then(Value::as_str))
            .map(str::to_owned)
            .collect();
        let child_chain = chain
            .iter()
            .cloned()
            .chain(std::iter::once(name.to_string()))
            .collect::<Vec<_>>();
        let max_depth = match definition.get("max_depth") {
            None => inherited_max_depth,
            Some(value) => {
                let depth = value.as_i64().ok_or_else(|| {
                    format!("Subagent '{name}' max_depth must be a non-negative integer")
                })?;
                if depth < 0 {
                    return Err(format!(
                        "Subagent '{name}' max_depth must be a non-negative integer"
                    ));
                }
                depth
            }
        };
        let pass_by_reference = match definition.get("pass_by_reference") {
            None => inherited_pass_by_reference,
            Some(value) => value
                .as_bool()
                .ok_or_else(|| format!("Subagent '{name}' pass_by_reference must be a boolean"))?,
        };
        let child_model = definition
            .get("model")
            .map(crate::speculative::draft_model)
            .transpose()?
            .unwrap_or_else(|| Arc::clone(model));
        if let Some(nested) = definition.get("subagents") {
            if let Some(dispatch) = build_dispatch_tool(
                nested,
                &child_model,
                &child_tools,
                &config,
                depth + 1,
                child_chain.clone(),
                max_depth,
                pass_by_reference,
                config_depth + 1,
            )? {
                child_tools.push(dispatch);
            }
        }
        let runner = CoreRunner::with_config(
            child_model,
            child_tools,
            max_turns,
            config.artifact_barrier.clone().unwrap_or_default(),
            config,
        );
        children.push(SubagentChild {
            name: name.to_string(),
            description,
            instructions,
            runner: Arc::new(runner),
            pass_by_reference,
            return_direct: definition
                .get("return_direct")
                .map(|value| {
                    value
                        .as_bool()
                        .ok_or_else(|| format!("Subagent '{name}' return_direct must be a boolean"))
                })
                .transpose()?
                .unwrap_or(false),
            max_depth,
        });
    }

    Ok(Some(Arc::new(SubagentDispatchTool::new(
        children, depth, chain,
    )?)))
}

#[async_trait]
impl ToolBackend for SubagentDispatchTool {
    fn name(&self) -> &str {
        "task"
    }
    fn description(&self) -> &str {
        &self.description
    }

    fn return_direct(&self) -> bool {
        self.children.len() == 1
            && self
                .children
                .values()
                .next()
                .is_some_and(|child| child.return_direct)
    }

    async fn call(&self, arguments: Value) -> Result<String, String> {
        self.execute(arguments, &HashMap::new(), None, None, None)
            .await
    }

    async fn call_with_source_data(
        &self,
        arguments: Value,
        source_data: &HashMap<String, String>,
    ) -> Result<String, ToolCallError> {
        self.execute(arguments, source_data, None, None, None)
            .await
            .map_err(ToolCallError::from_legacy)
    }

    async fn call_with_runtime_context(
        &self,
        arguments: Value,
        context: crate::ToolCallContext<'_>,
    ) -> Result<String, ToolCallError> {
        let empty_source = HashMap::new();
        self.execute(
            arguments,
            context.source_data.unwrap_or(&empty_source),
            context.cancellation,
            context.trace_id,
            context.parent_span_id,
        )
        .await
        .map_err(ToolCallError::from_legacy)
    }

    fn schema_json(&self) -> Option<Value> {
        Some(self.schema.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::{normalize_task_arguments, task_tool_parameters_schema};
    use async_trait::async_trait;
    use serde_json::{json, Value};

    #[test]
    fn task_schema_exposes_only_canonical_required_arguments() {
        let schema =
            task_tool_parameters_schema(&[("shard_analyst".into(), "Analyze telemetry".into())]);
        assert_eq!(schema["required"], json!(["subagent_name", "prompt"]));
        assert_eq!(schema["additionalProperties"], json!(false));
        assert_eq!(
            schema["properties"]["subagent_name"]["enum"],
            json!(["shard_analyst"])
        );
        assert!(schema["properties"].get("extra").is_none());
    }

    #[test]
    fn task_arguments_accept_legacy_aliases_and_ignore_variadic_extras() {
        let normalized = normalize_task_arguments(&json!({
            "subagent_type": "shard_analyst",
            "description": "Diagnose the incident",
            "context": "Use the fetched telemetry handle",
            "extra": "legacy variadic field",
        }))
        .unwrap();
        assert_eq!(normalized.subagent_name, "shard_analyst");
        assert_eq!(normalized.prompt, "Diagnose the incident");
        assert_eq!(
            normalized.context.as_deref(),
            Some("Use the fetched telemetry handle")
        );
    }

    #[test]
    fn canonical_arguments_take_precedence_over_aliases() {
        let normalized = normalize_task_arguments(&json!({
            "subagent_name": "canonical",
            "subagent": "legacy",
            "prompt": "canonical prompt",
            "task": "legacy prompt",
        }))
        .unwrap();
        assert_eq!(normalized.subagent_name, "canonical");
        assert_eq!(normalized.prompt, "canonical prompt");
        assert_eq!(normalized.context, None);
    }

    #[test]
    fn task_prompt_scopes_related_source_and_preserves_source_references() {
        let prepared = super::prepare_task_prompt(
            "Review the invoice totals",
            &[
                ("customer_notes".into(), "Private notes".into()),
                ("invoice_data".into(), "Subtotal: 10; total: 12".into()),
            ],
            false,
            "Analyze $SOURCE_DATA:invoice_data",
        );
        assert_eq!(prepared["prompt"], "Review the invoice totals");
        assert_eq!(
            prepared["source_data"]["invoice_data"],
            "Subtotal: 10; total: 12"
        );
        assert!(prepared["source_data"].get("customer_notes").is_none());
    }

    #[test]
    fn task_prompt_adds_shared_context_reference_note() {
        let prepared = super::prepare_task_prompt(
            "Analyze the incident",
            &[("incident_log".into(), "rows".into())],
            true,
            "",
        );
        assert!(prepared["prompt"]
            .as_str()
            .unwrap()
            .contains("[Context Reference]"));
        assert_eq!(prepared["context_keys"], json!(["incident_log"]));
    }

    #[test]
    fn recursion_guard_prioritizes_cycles_and_reports_the_chain() {
        let chain = vec!["parent".to_string(), "worker".to_string()];
        let cycle = super::check_recursion_guard("parent", 1, &chain, 5);
        assert_eq!(cycle["allowed"], false);
        assert_eq!(cycle["reason"], "cycle");
        assert_eq!(cycle["chain"], json!(["parent", "worker"]));

        let depth = super::check_recursion_guard("child", 3, &chain, 3);
        assert_eq!(depth["allowed"], false);
        assert_eq!(depth["reason"], "depth");
        assert_eq!(depth["depth"], 4);
        assert_eq!(depth["chain"], json!(["parent", "worker", "child"]));
    }

    struct EchoChildModel;

    #[async_trait]
    impl crate::ModelBackend for EchoChildModel {
        async fn generate(
            &self,
            history: &[crate::types::ChatMessage],
        ) -> Result<crate::types::ModelResponse, String> {
            let content = history
                .iter()
                .rev()
                .find(|message| message.role == "user")
                .and_then(|message| message.content.clone())
                .unwrap_or_default();
            Ok(crate::types::ModelResponse {
                content: Some(content),
                tool_calls: Vec::new(),
                prompt_tokens: 0,
                cached_prompt_tokens: 0,
                cache_write_tokens: 0,
                completion_tokens: 0,
                reasoning_tokens: 0,
                total_tokens: 0,
                latency_ms: 0.0,
                provider: None,
                model: None,
                estimated_cost_usd: Some(0.0),
                cost_rate_provenance: None,
            })
        }
    }

    struct ToolCaptureModel(std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>>);

    #[async_trait]
    impl crate::ModelBackend for ToolCaptureModel {
        async fn generate(
            &self,
            _history: &[crate::types::ChatMessage],
        ) -> Result<crate::types::ModelResponse, String> {
            Ok(crate::types::ModelResponse {
                content: Some("completed".into()),
                tool_calls: Vec::new(),
                prompt_tokens: 0,
                cached_prompt_tokens: 0,
                cache_write_tokens: 0,
                completion_tokens: 0,
                reasoning_tokens: 0,
                total_tokens: 0,
                latency_ms: 0.0,
                provider: None,
                model: None,
                estimated_cost_usd: Some(0.0),
                cost_rate_provenance: None,
            })
        }

        async fn generate_with_tools(
            &self,
            history: &[crate::types::ChatMessage],
            tools: &[Value],
        ) -> Result<crate::types::ModelResponse, String> {
            self.0.lock().unwrap().push(
                tools
                    .iter()
                    .filter_map(|tool| tool.pointer("/function/name").and_then(Value::as_str))
                    .map(str::to_owned)
                    .collect(),
            );
            self.generate(history).await
        }
    }

    struct NamedTool(&'static str);

    #[async_trait]
    impl crate::ToolBackend for NamedTool {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "test tool"
        }
        fn schema_json(&self) -> Option<Value> {
            Some(json!({"type":"object","properties":{}}))
        }
        async fn call(&self, _arguments: Value) -> Result<String, String> {
            Ok("called".into())
        }
    }

    struct NestedTaskModel(
        std::sync::Mutex<std::collections::VecDeque<crate::types::ModelResponse>>,
    );

    #[async_trait]
    impl crate::ModelBackend for NestedTaskModel {
        async fn generate(
            &self,
            _history: &[crate::types::ChatMessage],
        ) -> Result<crate::types::ModelResponse, String> {
            self.0
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| "nested subagent model script exhausted".to_string())
        }
    }

    fn model_response(
        content: Option<&str>,
        tool_calls: Vec<crate::types::ToolCall>,
    ) -> crate::types::ModelResponse {
        crate::types::ModelResponse {
            content: content.map(str::to_owned),
            tool_calls,
            prompt_tokens: 0,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: 0,
            reasoning_tokens: 0,
            total_tokens: 0,
            latency_ms: 0.0,
            provider: None,
            model: None,
            estimated_cost_usd: Some(0.0),
            cost_rate_provenance: None,
        }
    }

    struct CancellationModel {
        entered: std::sync::Arc<tokio::sync::Notify>,
        dropped: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    struct MarkDropped(std::sync::Arc<std::sync::atomic::AtomicBool>);

    impl Drop for MarkDropped {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl crate::ModelBackend for CancellationModel {
        async fn generate(
            &self,
            _history: &[crate::types::ChatMessage],
        ) -> Result<crate::types::ModelResponse, String> {
            let _drop_marker = MarkDropped(std::sync::Arc::clone(&self.dropped));
            self.entered.notify_one();
            std::future::pending::<Result<crate::types::ModelResponse, String>>().await
        }
    }

    #[test]
    fn portable_subagent_descriptions_are_shared_in_the_task_tool_contract() {
        let model: std::sync::Arc<dyn crate::ModelBackend> = std::sync::Arc::new(EchoChildModel);
        let defaulted = super::build_dispatch_tool(
            &json!([{"name":"reviewer"}]),
            &model,
            &[],
            &crate::RunnerConfig::default(),
            0,
            Vec::new(),
            3,
            false,
            0,
        )
        .unwrap()
        .unwrap();
        assert!(defaulted
            .description()
            .contains("reviewer: Subagent reviewer"));

        let described = super::build_dispatch_tool(
            &json!([{"name":"analyst", "description":"Analyze financial data"}]),
            &model,
            &[],
            &crate::RunnerConfig::default(),
            0,
            Vec::new(),
            3,
            false,
            0,
        )
        .unwrap()
        .unwrap();
        assert!(described
            .description()
            .contains("analyst: Analyze financial data"));

        let multiple_children = super::build_dispatch_tool(
            &json!([{"name":"analyst","return_direct":true},{"name":"reviewer"}]),
            &model,
            &[],
            &crate::RunnerConfig::default(),
            0,
            Vec::new(),
            3,
            false,
            0,
        )
        .unwrap()
        .unwrap();
        assert!(!multiple_children.return_direct());
    }

    #[test]
    fn portable_subagent_configuration_rejects_invalid_shared_limits() {
        let model: std::sync::Arc<dyn crate::ModelBackend> = std::sync::Arc::new(EchoChildModel);
        for (definition, expected) in [
            (
                json!({"name":"child","max_turns":0}),
                "max_turns must be a positive integer",
            ),
            (
                json!({"name":"child","max_turns":-1}),
                "max_turns must be a positive integer",
            ),
            (
                json!({"name":"child","max_depth":-1}),
                "max_depth must be a non-negative integer",
            ),
            (
                json!({"name":"child","max_depth":"2"}),
                "max_depth must be a non-negative integer",
            ),
            (
                json!({"name":"child","pass_by_reference":"yes"}),
                "pass_by_reference must be a boolean",
            ),
            (
                json!({"name":"child","return_direct":"yes"}),
                "return_direct must be a boolean",
            ),
            (
                json!({"name":"child","return_direct":"yes"}),
                "return_direct must be a boolean",
            ),
            (
                json!({"name":"child","tools":"lookup"}),
                "tools must be an array of names",
            ),
            (
                json!({"name":"child","model":{"providers":[]}}),
                "providers must not be empty",
            ),
        ] {
            let error = super::build_dispatch_tool(
                &json!([definition]),
                &model,
                &[],
                &crate::RunnerConfig::default(),
                0,
                Vec::new(),
                3,
                false,
                0,
            )
            .err()
            .unwrap();
            assert!(
                error.contains(expected),
                "unexpected validation error: {error}"
            );
        }
    }

    #[tokio::test]
    async fn shared_dispatch_runs_child_with_scoped_source_data() {
        use crate::ToolBackend;

        let runner = crate::CoreRunner::with_config(
            std::sync::Arc::new(EchoChildModel),
            Vec::new(),
            3,
            Default::default(),
            crate::RunnerConfig::default(),
        );
        let dispatch = super::SubagentDispatchTool::new(
            vec![super::SubagentChild {
                name: "invoice_reviewer".into(),
                description: "Review invoice data".into(),
                instructions: "Check arithmetic".into(),
                runner: std::sync::Arc::new(runner),
                pass_by_reference: false,
                return_direct: true,
                max_depth: 3,
            }],
            0,
            Vec::new(),
        )
        .unwrap();
        assert!(dispatch.return_direct());
        let result = dispatch
            .call_with_source_data(
                json!({"subagent_name":"invoice_reviewer","prompt":"Review the invoice"}),
                &std::collections::HashMap::from([
                    ("invoice_data".into(), "total: 42".into()),
                    (
                        "unrelated_notes".into(),
                        "private notes unrelated to this invoice".into(),
                    ),
                ]),
            )
            .await
            .unwrap();
        assert!(result.contains("[Source Data — invoice_data]"));
        assert!(result.contains("total: 42"));
        assert!(
            !result.contains("unrelated_notes"),
            "unrelated source data must not be included in the child prompt"
        );
        assert!(
            !result.contains("private notes unrelated to this invoice"),
            "unrelated source payload must not be disclosed to the child"
        );
    }

    #[tokio::test]
    async fn child_model_receives_only_its_configured_tool_allowlist() {
        let captured_tools = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let model: std::sync::Arc<dyn crate::ModelBackend> =
            std::sync::Arc::new(ToolCaptureModel(std::sync::Arc::clone(&captured_tools)));
        let available_tools: Vec<std::sync::Arc<dyn crate::ToolBackend>> = vec![
            std::sync::Arc::new(NamedTool("lookup")),
            std::sync::Arc::new(NamedTool("delete_record")),
        ];
        let dispatch = super::build_dispatch_tool(
            &json!([{"name":"reader","tools":["lookup"]}]),
            &model,
            &available_tools,
            &crate::RunnerConfig::default(),
            0,
            Vec::new(),
            3,
            false,
            0,
        )
        .unwrap()
        .unwrap();

        dispatch
            .call(json!({"subagent_name":"reader","prompt":"Read the record"}))
            .await
            .unwrap();
        assert_eq!(*captured_tools.lock().unwrap(), vec![vec!["lookup"]]);
    }

    #[tokio::test]
    async fn portable_nested_subagent_dispatch_completes_recursively() {
        let model: std::sync::Arc<dyn crate::ModelBackend> =
            std::sync::Arc::new(NestedTaskModel(std::sync::Mutex::new(
                vec![
                    model_response(
                        None,
                        vec![crate::types::ToolCall {
                            id: "call_nested".into(),
                            name: "task".into(),
                            arguments: json!({
                                "subagent_name":"fact_checker",
                                "prompt":"Verify the claim"
                            }),
                        }],
                    ),
                    model_response(Some("The claim is supported."), Vec::new()),
                    model_response(Some("Fact check complete."), Vec::new()),
                ]
                .into(),
            )));
        let dispatch = super::build_dispatch_tool(
            &json!([{
                "name":"analyst",
                "subagents":[{"name":"fact_checker","instructions":"Verify facts."}]
            }]),
            &model,
            &[],
            &crate::RunnerConfig::default(),
            0,
            Vec::new(),
            3,
            false,
            0,
        )
        .unwrap()
        .unwrap();

        let result = dispatch
            .call(json!({"subagent_name":"analyst","prompt":"Analyze this claim"}))
            .await
            .unwrap();
        assert_eq!(result, "Fact check complete.");
    }

    #[tokio::test]
    async fn cancelling_parent_execution_cancels_nested_child_model_call() {
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let model: std::sync::Arc<dyn crate::ModelBackend> =
            std::sync::Arc::new(CancellationModel {
                entered: std::sync::Arc::clone(&entered),
                dropped: std::sync::Arc::clone(&dropped),
            });
        let dispatch = super::build_dispatch_tool(
            &json!([{"name":"worker"}]),
            &model,
            &[],
            &crate::RunnerConfig::default(),
            0,
            Vec::new(),
            3,
            false,
            0,
        )
        .unwrap()
        .unwrap();
        let cancellation = tokio_util::sync::CancellationToken::new();
        let child_cancellation = cancellation.clone();
        let running = tokio::spawn(async move {
            dispatch
                .call_with_runtime_context(
                    json!({"subagent_name":"worker","prompt":"Wait for cancellation"}),
                    crate::ToolCallContext {
                        source_data: None,
                        cancellation: Some(&child_cancellation),
                        trace_id: Some("trace-parent"),
                        parent_span_id: Some("abcdef0123456789"),
                    },
                )
                .await
        });

        entered.notified().await;
        cancellation.cancel();
        let result = running.await.unwrap().unwrap_err();
        assert!(format!("{result:?}").contains("StreamCancelled: execution cancelled"));
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn nested_child_run_uses_parent_trace_and_span() {
        let logger = crate::SqliteWalLogger::in_memory().unwrap();
        let model: std::sync::Arc<dyn crate::ModelBackend> = std::sync::Arc::new(EchoChildModel);
        let dispatch = super::build_dispatch_tool(
            &json!([{"name":"worker"}]),
            &model,
            &[],
            &crate::RunnerConfig {
                wal_logger: Some(logger.clone()),
                ..Default::default()
            },
            0,
            Vec::new(),
            3,
            false,
            0,
        )
        .unwrap()
        .unwrap();
        dispatch
            .call_with_runtime_context(
                json!({"subagent_name":"worker","prompt":"Inspect the issue"}),
                crate::ToolCallContext {
                    source_data: None,
                    cancellation: None,
                    trace_id: Some("shared-trace"),
                    parent_span_id: Some("fedcba9876543210"),
                },
            )
            .await
            .unwrap();

        let spans = logger.list_spans_with_parents("shared-trace").unwrap();
        let child_run = spans
            .iter()
            .find(|span| span.3 == "worker" && span.4 == "agent_run")
            .expect("nested agent run should be recorded under the parent's trace");
        assert_eq!(child_run.2.as_deref(), Some("fedcba9876543210"));
    }

    #[tokio::test]
    async fn unknown_subagent_errors_list_available_children_deterministically() {
        let model: std::sync::Arc<dyn crate::ModelBackend> = std::sync::Arc::new(EchoChildModel);
        let dispatch = super::build_dispatch_tool(
            &json!([{"name":"zebra"},{"name":"analyst"},{"name":"reviewer"}]),
            &model,
            &[],
            &crate::RunnerConfig::default(),
            0,
            Vec::new(),
            3,
            false,
            0,
        )
        .unwrap()
        .unwrap();

        let error = dispatch
            .call(json!({"subagent_name":"missing","prompt":"Do work"}))
            .await
            .unwrap_err();
        assert_eq!(
            error,
            "Unknown subagent 'missing'. Available: analyst, reviewer, zebra"
        );
    }
}
