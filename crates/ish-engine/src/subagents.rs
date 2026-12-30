use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

use crate::{CoreRunner, CoreRunnerError, HostHandleAccessError, ToolBackend, ToolCallError};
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
/// The other names models send for these arguments are accepted by
/// [`normalize_task_arguments`], but are deliberately omitted from the model-facing schema.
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

/// The members of a portable subagent definition (agent.run `subagents` item), in their order.
const DEFINITION_MEMBERS: [&str; 10] = [
    "name",
    "description",
    "instructions",
    "tools",
    "max_turns",
    "max_depth",
    "pass_by_reference",
    "model",
    "return_direct",
    "subagents",
];

/// A portable subagent definition as an agent.run `subagents` item: unset (null) members are left
/// out, as are `return_direct: false` and an empty `subagents`; children are normalized the same
/// way. The name must be a non-empty string; unknown members are refused.
pub fn normalize_definition(definition: &Value) -> Result<Value, String> {
    let object = definition
        .as_object()
        .ok_or("a subagent definition must be an object")?;
    if let Some(unknown) = object
        .keys()
        .find(|key| !DEFINITION_MEMBERS.contains(&key.as_str()))
    {
        return Err(format!("unknown subagent definition member '{unknown}'"));
    }
    if !object
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(|name| !name.is_empty())
    {
        return Err("a subagent definition needs a non-empty name".into());
    }
    let mut out = serde_json::Map::new();
    for member in DEFINITION_MEMBERS {
        let value = match object.get(member) {
            None | Some(Value::Null) | Some(Value::Bool(false)) if member == "return_direct" => {
                continue
            }
            None | Some(Value::Null) => continue,
            Some(Value::Array(children)) if member == "subagents" => {
                if children.is_empty() {
                    continue;
                }
                Value::Array(
                    children
                        .iter()
                        .map(normalize_definition)
                        .collect::<Result<_, _>>()?,
                )
            }
            Some(value) => value.clone(),
        };
        out.insert(member.to_owned(), value);
    }
    Ok(Value::Object(out))
}

/// Normalize the arguments of a `task` call into the cross-language form. `subagent_type`,
/// `subagent`, `description` and `task` are accepted because models send those names today (the
/// data plane's rule for a tool call's arguments accepts the same ones).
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
    ) -> Result<String, ToolCallError> {
        let request = normalize_task_arguments(&arguments).map_err(ToolCallError::from_legacy)?;
        let Some(child) = self.children.get(&request.subagent_name) else {
            let mut available = self.children.keys().cloned().collect::<Vec<_>>();
            available.sort();
            return Err(ToolCallError::from_legacy(format!(
                "Unknown subagent '{}'. Available: {}",
                request.subagent_name,
                available.join(", ")
            )));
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
            return Err(ToolCallError::from_legacy(if reason == "cycle" {
                format!("Circular subagent delegation detected: {chain}")
            } else {
                format!(
                    "Subagent recursion depth {} exceeded max_depth={}. Delegation chain: {chain}",
                    guard["depth"].as_i64().unwrap_or(self.depth + 1),
                    child.max_depth
                )
            }));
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
        // The call that started this subagent: its events go to the parent's
        // stream under that call, and its trajectory goes to the parent loop.
        let scope = CURRENT_CALL.try_with(Clone::clone).ok();
        let mut child_events: Vec<crate::types::StreamEvent> = Vec::new();
        let mut child_sequence = 0u64;
        let parent_call = scope.as_ref().map(|scope| scope.call_id.clone());
        let mut child_attempts = crate::turn_loop::ChunkAttempts::default();
        let mut edits = crate::session::ChildEdits::default();
        let mut on_child_event = |mut event: crate::types::StreamEvent| {
            event.sequence = Some(child_sequence);
            child_sequence += 1;
            // The session's copy numbers the child's chunks with their attempt, as its own.
            let mut numbered = child_attempts.number(event.clone());
            if let Some(parent_call) = parent_call.as_deref() {
                edits.note(&mut numbered);
                // (a loop's own events are all of kinds a session takes)
                let _ = crate::session::forward_child_event(parent_call, numbered);
            }
            child_events.push(event);
        };
        // The child's own depth limit is the one its background jobs are held to.
        let position = current_delegation().map(|state| DelegationState {
            max_depth: child.max_depth,
            ..state
        });
        let run = within_delegation(
            position,
            Box::pin(child.runner.run_child(
                trace_id.unwrap_or(&run_id).to_string(),
                Some(child.instructions.clone()),
                prompt,
                inherited,
                cancellation.cloned(),
                trace_id.map(str::to_string),
                parent_span_id.map(str::to_string),
                Some(&mut on_child_event),
            )),
        );
        let result = RUN_FOR_CALL
            .scope(parent_call.clone(), run)
            .await
            .map_err(child_failure)?;
        if let Some(scope) = scope {
            scope.records.lock().push(SubagentRecord {
                parent_call_id: scope.call_id.clone(),
                name: child.name.clone(),
                content: result.content.clone(),
                stop_reason: result.stop_reason.as_str().to_string(),
                history: result.history.clone(),
                events: child_events,
            });
        }
        if result.stop_reason == crate::types::StopReason::Cancelled {
            // A cancelled child ends the parent's call too.
            return Err(ToolCallError::from_legacy(
                "StreamCancelled: execution cancelled".to_string(),
            ));
        }
        subagent_answer(&child.name, result.stop_reason, result.content)
            .map_err(ToolCallError::from_legacy)
    }
}

/// The parent's failure for a child run that failed: a run that a tool or the data plane ended ends
/// the parent's too; any other failure is the parent model's to read.
fn child_failure(error: CoreRunnerError) -> ToolCallError {
    let text = error.to_string();
    match error {
        CoreRunnerError::SandboxUnavailable(reason) => ToolCallError::sandbox_unavailable(reason),
        CoreRunnerError::ToolExecution(_)
        | CoreRunnerError::SecurityPolicyViolation(_)
        | CoreRunnerError::DataPlane(_)
        | CoreRunnerError::HostHandleAccess(HostHandleAccessError::Denied { .. }) => {
            ToolCallError::Fatal(text)
        }
        _ => ToolCallError::from_legacy(text),
    }
}

/// The parent's result of a child run: its answer, or a failure that says how the child stopped
/// when it did not finish (the parent model must not take an empty or partial reply as done).
fn subagent_answer(
    name: &str,
    stop_reason: crate::types::StopReason,
    content: String,
) -> Result<String, String> {
    use crate::types::StopReason;
    let partial = |content: &str| {
        if content.trim().is_empty() {
            String::new()
        } else {
            format!(" Its last reply: {content}")
        }
    };
    match stop_reason {
        StopReason::LengthError => Err(format!(
            "subagent '{name}' did not finish: its reply was cut off at the length limit.{}",
            partial(&content)
        )),
        StopReason::EmptyFinal => Err(format!(
            "subagent '{name}' did not finish: it ended with an empty reply."
        )),
        StopReason::MaxTurns => Err(format!(
            "subagent '{name}' did not finish: it reached its turn limit.{}",
            partial(&content)
        )),
        _ => Ok(content),
    }
}

tokio::task_local! {
    /// The tool call being run, set by the loop around each call so a
    /// dispatching tool knows which call started it.
    pub(crate) static CURRENT_CALL: CallScope;
}

/// The call a tool runs under and where its subagents report back.
#[derive(Clone)]
pub(crate) struct CallScope {
    pub(crate) call_id: String,
    /// The call whose subagent makes this one.
    pub(crate) parent: Option<String>,
    /// The model made no other call in the same reply.
    pub(crate) alone: bool,
    pub(crate) records: Arc<parking_lot::Mutex<Vec<SubagentRecord>>>,
    /// The masker that resolved the secrets in the call's arguments.
    masker: Option<crate::permissions::SecretMasker>,
}

impl CallScope {
    pub(crate) fn new(call_id: impl Into<String>) -> Self {
        Self {
            call_id: call_id.into(),
            parent: CURRENT_CALL.try_with(|scope| scope.call_id.clone()).ok(),
            alone: true,
            records: Arc::default(),
            masker: None,
        }
    }

    pub(crate) fn with_masker(mut self, masker: Option<crate::permissions::SecretMasker>) -> Self {
        self.masker = masker;
        self
    }

    /// The call's arguments as others than the tool may see them: a secret is its token.
    pub(crate) fn shown(&self, arguments: &serde_json::Value) -> serde_json::Value {
        match &self.masker {
            Some(masker) => masker.with_tokens(arguments),
            None => arguments.clone(),
        }
    }

    /// The scope of one of a reply's `calls` calls.
    pub(crate) fn among(call_id: impl Into<String>, calls: usize) -> Self {
        Self {
            alone: calls == 1,
            ..Self::new(call_id)
        }
    }

    /// The `subagent` events of the call's finished subagents.
    pub(crate) fn subagent_events(&self) -> Vec<crate::types::StreamEvent> {
        self.records
            .lock()
            .drain(..)
            .map(|record| crate::types::StreamEvent {
                event_type: "subagent".to_string(),
                data: serde_json::json!({
                    "parent_call_id": record.parent_call_id,
                    "name": record.name,
                    "content": record.content,
                    "stop_reason": record.stop_reason,
                    "history": record.history,
                    "events": record.events,
                }),
                ..Default::default()
            })
            .collect()
    }
}

/// What one finished subagent run leaves for the parent loop.
#[derive(Debug, Clone)]
pub(crate) struct SubagentRecord {
    pub(crate) parent_call_id: String,
    pub(crate) name: String,
    pub(crate) content: String,
    pub(crate) stop_reason: String,
    pub(crate) history: Vec<crate::types::ChatMessage>,
    pub(crate) events: Vec<crate::types::StreamEvent>,
}

/// Adds the readers of the stored full outputs of `tools`, where the definition's tool list leaves them
/// out: a cut result names a file, and the subagent must be able to open it. With ish's own `bash` it can
/// open the files of the other own tools without one.
fn mount_output_readers(tools: &mut Vec<Arc<dyn ToolBackend>>) {
    let has_shell = tools
        .iter()
        .any(|tool| tool.own_tool() && tool.name() == "bash");
    let readers: Vec<_> = tools
        .iter()
        .filter(|tool| !(has_shell && tool.own_tool()))
        .filter_map(|tool| tool.output_reader())
        .collect();
    for reader in readers {
        if tools.iter().all(|tool| tool.name() != reader.name()) {
            tools.push(reader);
        }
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
                usize::try_from(turns).unwrap_or(usize::MAX)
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
        if selected.is_some() {
            mount_output_readers(&mut child_tools);
        }

        let mut config = parent_config.clone();
        config.agent_name = name.to_string();
        config.max_turns = max_turns;
        // What the resumed parent had used is not the child's.
        config.spent = None;
        // Nor are the messages the user sends into the parent's run.
        config.safe_points = None;
        // The child has a context of its own.
        config.meter = None;
        // The parent's run reports the warnings of its settings once.
        config.startup_warnings.clear();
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
            .filter(|own| !crate::speculative::unset_model(own))
            .map(|own| crate::speculative::draft_model(own, config.model_timeout))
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
        self.call_classified(arguments)
            .await
            .map_err(ToolCallError::into_message)
    }

    async fn call_classified(&self, arguments: Value) -> Result<String, ToolCallError> {
        self.execute(arguments, &HashMap::new(), None, None, None)
            .await
    }

    async fn call_with_source_data(
        &self,
        arguments: Value,
        source_data: &HashMap<String, String>,
    ) -> Result<String, ToolCallError> {
        self.execute(arguments, source_data, None, None, None).await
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
    }

    fn schema_json(&self) -> Option<Value> {
        Some(self.schema.clone())
    }
}

/// Callback name under which Rust invokes a host-executed subagent through the
/// ordinary host tool callback. The model-facing tool name stays `task`.
pub const HOST_SUBAGENT_CALLBACK_NAME: &str = "__ish_host_subagent";

/// Shared text for a run that declares Rust-native subagents together with a
/// host-serviced `task` tool. One `task` tool cannot route to both today.
pub const MIXED_SUBAGENTS_ERROR: &str =
    "agent.run cannot mix native subagents with a host tool named 'task'";

/// Error-envelope codes for a refused delegation.
pub const SUBAGENT_CYCLE_CODE: &str = "subagent_cycle";
pub const SUBAGENT_DEPTH_EXCEEDED_CODE: &str = "subagent_depth_exceeded";

/// One host-executed child agent as declared in `host_subagents`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostSubagentDescriptor {
    pub name: String,
    pub description: String,
    pub return_direct: bool,
    pub requires_approval: bool,
}

/// Parse the `host_subagents` descriptor array.
pub fn parse_host_subagent_descriptors(
    descriptors: &Value,
) -> Result<Vec<HostSubagentDescriptor>, String> {
    let items = descriptors
        .as_array()
        .ok_or("host_subagents must be an array of descriptors")?;
    items
        .iter()
        .map(|item| {
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.trim().is_empty())
                .ok_or_else(|| "host subagent descriptors require a non-empty name".to_string())?;
            Ok(HostSubagentDescriptor {
                name: name.to_string(),
                description: item
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                return_direct: item.get("return_direct").and_then(Value::as_bool) == Some(true),
                requires_approval: item.get("requires_approval").and_then(Value::as_bool)
                    == Some(true),
            })
        })
        .collect::<Result<Vec<_>, String>>()
}

/// Reject two host subagents that share a name.
pub fn ensure_unique_host_subagent_names(
    descriptors: &[HostSubagentDescriptor],
) -> Result<(), String> {
    let mut names = std::collections::HashSet::new();
    for descriptor in descriptors {
        if !names.insert(descriptor.name.as_str()) {
            return Err(format!(
                "host subagent names must be unique: duplicate '{}'",
                descriptor.name
            ));
        }
    }
    Ok(())
}

/// Model-facing description of the host `task` tool.
pub fn host_task_tool_description<S: AsRef<str>>(names: &[S]) -> String {
    let quoted = names
        .iter()
        .map(|name| format!("'{}'", name.as_ref()))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "Delegate a task to a specialized autonomous subagent ({quoted}). Provide subagent_name and prompt."
    )
}

/// Tool-result text for a `task` call that names no declared host subagent.
/// Names are listed in the order given (declaration order for descriptors).
pub fn unknown_host_subagent_message<S: AsRef<str>>(name: &str, available: &[S]) -> String {
    format!(
        "Error: Unknown subagent '{name}'. Available: {}",
        available
            .iter()
            .map(AsRef::as_ref)
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// Position of a run in a delegation chain. `chain` lists the running agents
/// from the outermost run to this one and `depth` is its length. The host
/// receives it with every host subagent invocation and passes it back
/// unchanged as `delegation` on a nested run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegationState {
    pub depth: i64,
    #[serde(default = "default_max_depth")]
    pub max_depth: i64,
    #[serde(default)]
    pub chain: Vec<String>,
    /// Opaque; pass it unchanged. Lets the nested run count its usage in the delegating run's
    /// totals (an id of [`crate::usage_scopes`], meaningful only in this process).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_scope: Option<String>,
}

fn default_max_depth() -> i64 {
    DEFAULT_MAX_DEPTH
}

/// Depth limit used when neither the run nor its `delegation` states one.
pub const DEFAULT_MAX_DEPTH: i64 = 3;

impl DelegationState {
    /// State of a run that was not started by a host subagent invocation.
    pub fn root(agent_name: &str, max_depth: i64) -> Self {
        Self {
            depth: 1,
            max_depth,
            chain: vec![agent_name.to_string()],
            usage_scope: None,
        }
    }

    /// State of the run of `agent_name` that a run at this state delegates to.
    fn child(&self, agent_name: &str) -> Self {
        let mut chain = self.chain.clone();
        chain.push(agent_name.to_string());
        Self {
            depth: self.depth.saturating_add(1),
            max_depth: self.max_depth,
            chain,
            usage_scope: self.usage_scope.clone(),
        }
    }
}

tokio::task_local! {
    /// The delegation state of the run this task belongs to.
    static RUN_DELEGATION: DelegationState;
    /// The call that this task's run answers, for the run of a subagent.
    static RUN_FOR_CALL: Option<String>;
}

/// The tool call that runs the subagent this task belongs to; `None` in the session's own agent.
pub(crate) fn call_of_run() -> Option<String> {
    RUN_FOR_CALL.try_with(Clone::clone).ok().flatten()
}

/// The delegation state of the run whose task (a tool call of it) this is; `None` outside a run.
pub fn current_delegation() -> Option<DelegationState> {
    RUN_DELEGATION.try_with(Clone::clone).ok()
}

/// Run `future` as part of the run at `state`: a run it starts is that run's child.
pub(crate) async fn within_delegation<F: std::future::Future>(
    state: Option<DelegationState>,
    future: F,
) -> F::Output {
    match state {
        Some(state) => RUN_DELEGATION.scope(state, future).await,
        None => future.await,
    }
}

/// The state of a run that starts here: the child of the run whose task this is, else the state
/// its request gave (`RunnerConfig::delegation`), else a root run. It refuses nothing: whoever
/// delegates checks the guard before the run starts.
pub(crate) fn starting_delegation(config: &crate::RunnerConfig) -> DelegationState {
    match current_delegation() {
        Some(parent) => parent.child(&config.agent_name),
        None => config
            .delegation
            .clone()
            .unwrap_or_else(|| DelegationState::root(&config.agent_name, DEFAULT_MAX_DEPTH)),
    }
}

/// A delegation the recursion guard refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegationRefusal {
    /// `subagent_cycle` or `subagent_depth_exceeded`.
    pub code: String,
    /// The text every binding reports.
    pub message: String,
    pub depth: i64,
    pub max_depth: i64,
    pub chain: Vec<String>,
    /// The agent already in the chain whose delegation closed the cycle (`subagent_cycle` only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_agent: Option<String>,
}

/// The refusal (code and Rust's text) of a `check_recursion_guard` decision that did not allow the
/// delegation; None when it did.
pub fn delegation_refusal(
    guard: &Value,
    max_depth: i64,
    target_agent: &str,
) -> Option<DelegationRefusal> {
    if guard["allowed"].as_bool().unwrap_or(false) {
        return None;
    }
    let chain = guard["chain"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect::<Vec<_>>();
    let joined = chain.join(" -> ");
    let depth = guard["depth"].as_i64().unwrap_or(0);
    let cycle = guard["reason"].as_str() == Some("cycle");
    Some(DelegationRefusal {
        code: if cycle {
            SUBAGENT_CYCLE_CODE
        } else {
            SUBAGENT_DEPTH_EXCEEDED_CODE
        }
        .to_string(),
        message: if cycle {
            format!("Circular subagent delegation detected: {joined}")
        } else {
            format!(
                "Subagent recursion depth {depth} exceeded max_depth={max_depth}. Delegation chain: {joined}"
            )
        },
        depth,
        max_depth,
        chain,
        target_agent: cycle.then(|| target_agent.to_string()),
    })
}

/// Admit a run that a host subagent invocation started. `incoming` is the
/// `delegation` value the host received, with `max_depth` already replaced by
/// the nested run's own limit when it states one. Returns the nested run's own
/// state, or the refusal when the agent is already in the chain or the chain
/// is at its depth limit.
pub fn check_run_delegation(
    agent_name: &str,
    incoming: &DelegationState,
) -> Result<DelegationState, DelegationRefusal> {
    let guard = check_recursion_guard(
        agent_name,
        incoming.depth,
        &incoming.chain,
        incoming.max_depth,
    );
    if let Some(refusal) = delegation_refusal(&guard, incoming.max_depth, agent_name) {
        return Err(refusal);
    }
    Ok(incoming.child(agent_name))
}

/// The members a `delegation` may have.
pub const DELEGATION_MEMBERS: [&str; 4] = ["chain", "depth", "max_depth", "usage_scope"];

/// Which member of `value` is missing or of the wrong kind, and what it must be. The value is not
/// repeated.
fn unreadable_delegation(value: &Value) -> Option<String> {
    let Some(members) = value.as_object() else {
        return Some("delegation must be an object".into());
    };
    let integer = |value: &Value| value.as_i64().is_some();
    if !members.contains_key("depth") {
        return Some("delegation.depth is required: an integer".into());
    }
    for member in ["depth", "max_depth"] {
        if members.get(member).is_some_and(|value| !integer(value)) {
            return Some(format!("delegation.{member} must be an integer"));
        }
    }
    if let Some(chain) = members.get("chain") {
        let Some(chain) = chain.as_array() else {
            return Some("delegation.chain must be an array of strings".into());
        };
        if let Some(index) = chain.iter().position(|item| !item.is_string()) {
            return Some(format!("delegation.chain[{index}] must be a string"));
        }
    }
    members
        .get("usage_scope")
        .filter(|value| !value.is_null() && !value.is_string())
        .map(|_| "delegation.usage_scope must be a string".into())
}

/// Resolve the delegation state of a run from its request: the `delegation`
/// member when a host forwarded one, otherwise a root state. The run's own
/// `max_depth` takes precedence over the forwarded limit.
pub fn run_delegation_state(
    agent_name: &str,
    delegation: Option<&Value>,
    own_max_depth: Option<i64>,
) -> Result<DelegationState, DelegationRefusal> {
    let Some(value) = delegation.filter(|value| !value.is_null()) else {
        return Ok(DelegationState::root(
            agent_name,
            own_max_depth.unwrap_or(DEFAULT_MAX_DEPTH),
        ));
    };
    let unreadable = |reason: String| DelegationRefusal {
        code: "invalid_delegation".into(),
        message: format!("Invalid delegation: {reason}"),
        depth: 0,
        max_depth: own_max_depth.unwrap_or(DEFAULT_MAX_DEPTH),
        chain: Vec::new(),
        target_agent: None,
    };
    if let Some(reason) = unreadable_delegation(value) {
        return Err(unreadable(reason));
    }
    // What is left to fail is a fault of the whole value; its text is not repeated.
    let mut incoming: DelegationState = serde_json::from_value(value.clone())
        .map_err(|_| unreadable("delegation cannot be read".into()))?;
    if let Some(max_depth) = own_max_depth {
        incoming.max_depth = max_depth;
    }
    check_run_delegation(agent_name, &incoming)
}

/// Arguments of one host subagent invocation, serialised as the callback's
/// arguments JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostSubagentInvocation {
    /// Always one of the declared host subagent names.
    pub subagent_name: String,
    /// The normalised prompt exactly as the model wrote it.
    pub prompt: String,
    pub context: Option<String>,
    /// `prompt` with the parent's relevant source data attached. It does not
    /// include `context`, which the host receives separately.
    pub prepared_prompt: String,
    /// The source-data projection selected for `prepared_prompt`.
    pub source_data: std::collections::BTreeMap<String, String>,
    /// State of the delegating run; forward it unchanged to a nested run.
    pub delegation: DelegationState,
}

/// Binding-specific transport that runs one host subagent.
#[async_trait]
pub trait HostSubagentInvoker: Send + Sync {
    /// An error is [`ToolCallError::Fatal`] when it ends the parent's run too.
    async fn invoke(&self, invocation: HostSubagentInvocation) -> Result<String, ToolCallError>;
}

/// Tool flags of the host `task` tool that a binding may set from its planned
/// descriptor. Name, description, parameters, `return_direct` and
/// `requires_approval` always come from the host subagent descriptors.
#[derive(Debug, Clone)]
pub struct HostDispatchToolOptions {
    pub read_only: bool,
    pub mutates: bool,
    pub parallel_safe: bool,
    pub raw_handles: bool,
    /// Argument objects already approved for this run (`approved_actions`).
    pub approved_arguments: Vec<Value>,
}

impl Default for HostDispatchToolOptions {
    fn default() -> Self {
        Self {
            read_only: true,
            mutates: false,
            parallel_safe: true,
            raw_handles: false,
            approved_arguments: Vec::new(),
        }
    }
}

impl HostDispatchToolOptions {
    /// Read the flags the same way a host callback tool descriptor is read.
    pub fn from_descriptor(tool: &Value, approved_actions: &[Value]) -> Result<Self, String> {
        let metadata = ish_data_plane::tool_backend::normalize_tool_execution_metadata(tool)?;
        Ok(Self {
            read_only: metadata.read_only,
            mutates: metadata.mutates,
            parallel_safe: metadata.parallel_safe.unwrap_or(metadata.read_only),
            raw_handles: tool
                .get("raw_handles")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            approved_arguments: approved_actions
                .iter()
                .filter(|action| action.get("name").and_then(Value::as_str) == Some("task"))
                .filter_map(|action| action.get("arguments").cloned())
                .collect(),
        })
    }
}

/// Rust-owned dispatch for host-executed subagents. Rust normalises the
/// model's arguments, answers unknown names, refuses circular delegation and
/// prepares the prompt; only running the child is left to the host.
pub struct HostSubagentDispatchTool {
    descriptors: Vec<HostSubagentDescriptor>,
    invoker: Arc<dyn HostSubagentInvoker>,
    description: String,
    schema: Value,
    delegation: DelegationState,
    pass_by_reference: bool,
    options: HostDispatchToolOptions,
    approved_arguments: std::sync::Mutex<Vec<Value>>,
}

impl HostSubagentDispatchTool {
    pub fn new(
        descriptors: Vec<HostSubagentDescriptor>,
        invoker: Arc<dyn HostSubagentInvoker>,
        delegation: DelegationState,
        pass_by_reference: bool,
        mut options: HostDispatchToolOptions,
    ) -> Result<Self, String> {
        if descriptors.is_empty() {
            return Err("Host subagent dispatch requires at least one descriptor".into());
        }
        ensure_unique_host_subagent_names(&descriptors)?;
        let agents = descriptors
            .iter()
            .map(|descriptor| (descriptor.name.clone(), descriptor.description.clone()))
            .collect::<Vec<_>>();
        let names = agents.iter().map(|(name, _)| name).collect::<Vec<_>>();
        let approved_arguments =
            std::sync::Mutex::new(std::mem::take(&mut options.approved_arguments));
        Ok(Self {
            description: host_task_tool_description(&names),
            schema: task_tool_parameters_schema(&agents),
            descriptors,
            invoker,
            delegation,
            pass_by_reference,
            options,
            approved_arguments,
        })
    }

    async fn execute(
        &self,
        arguments: Value,
        source_data: &HashMap<String, String>,
    ) -> Result<String, ToolCallError> {
        let request = normalize_task_arguments(&arguments).map_err(ToolCallError::from_legacy)?;
        if !self
            .descriptors
            .iter()
            .any(|descriptor| descriptor.name == request.subagent_name)
        {
            let available = self
                .descriptors
                .iter()
                .map(|descriptor| descriptor.name.as_str())
                .collect::<Vec<_>>();
            return Ok(unknown_host_subagent_message(
                &request.subagent_name,
                &available,
            ));
        }
        // The cycle and depth checks belong to the child: the nested run that receives
        // `delegation` refuses itself with a coded error (subagent_cycle or
        // subagent_depth_exceeded), which ends every enclosing run.
        let mut ordered_source = source_data.iter().collect::<Vec<_>>();
        ordered_source.sort_by(|left, right| left.0.cmp(right.0));
        let source_items = ordered_source
            .into_iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect::<Vec<_>>();
        let prepared =
            prepare_task_prompt(&request.prompt, &source_items, self.pass_by_reference, "");
        let invocation = HostSubagentInvocation {
            prepared_prompt: prepared["prompt"]
                .as_str()
                .unwrap_or(&request.prompt)
                .to_string(),
            source_data: prepared["source_data"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(key, value)| {
                    value.as_str().map(|value| (key.clone(), value.to_string()))
                })
                .collect(),
            subagent_name: request.subagent_name,
            prompt: request.prompt,
            context: request.context,
            // The nested run joins this run's totals and budgets through the scope id.
            delegation: DelegationState {
                usage_scope: crate::usage_scopes::current_usage_scope_id(),
                ..self.delegation.clone()
            },
        };
        self.invoker.invoke(invocation).await
    }
}

/// Build the host `task` dispatch tool from the `host_subagents` descriptor
/// array. Returns `None` when no host subagent is declared.
pub fn build_host_dispatch_tool(
    descriptors: &Value,
    invoker: Arc<dyn HostSubagentInvoker>,
    delegation: &DelegationState,
    pass_by_reference: bool,
    options: HostDispatchToolOptions,
) -> Result<Option<Arc<dyn ToolBackend>>, String> {
    let descriptors = parse_host_subagent_descriptors(descriptors)?;
    if descriptors.is_empty() {
        return Ok(None);
    }
    Ok(Some(Arc::new(HostSubagentDispatchTool::new(
        descriptors,
        invoker,
        delegation.clone(),
        pass_by_reference,
        options,
    )?)))
}

#[async_trait]
impl ToolBackend for HostSubagentDispatchTool {
    fn name(&self) -> &str {
        "task"
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn schema_json(&self) -> Option<Value> {
        Some(self.schema.clone())
    }
    fn read_only(&self) -> bool {
        self.options.read_only
    }
    /// The host runs the subagent: whatever its tools do, the core does not see.
    fn hands_off_work(&self) -> bool {
        true
    }
    fn mutates(&self) -> bool {
        self.options.mutates
    }
    fn parallel_safe(&self) -> bool {
        self.options.parallel_safe
    }
    fn raw_handles(&self) -> bool {
        self.options.raw_handles
    }
    fn return_direct(&self) -> bool {
        self.descriptors.len() == 1 && self.descriptors[0].return_direct
    }
    /// No host subagent can be declared read-only.
    fn host_function(&self) -> Option<bool> {
        Some(false)
    }
    fn declared_read_only(&self) -> bool {
        false
    }
    fn requires_approval(&self) -> Result<bool, String> {
        Ok(self
            .descriptors
            .iter()
            .any(|descriptor| descriptor.requires_approval))
    }
    fn approval_granted(&self) -> bool {
        false
    }
    fn approval_granted_for(&self, arguments: &Value) -> bool {
        let Ok(mut approved) = self.approved_arguments.lock() else {
            return false;
        };
        if let Some(index) = approved.iter().position(|value| value == arguments) {
            approved.remove(index);
            true
        } else {
            false
        }
    }
    fn cancellation_interrupts_in_flight(&self) -> bool {
        false
    }

    async fn call(&self, arguments: Value) -> Result<String, String> {
        self.call_classified(arguments)
            .await
            .map_err(ToolCallError::into_message)
    }

    async fn call_classified(&self, arguments: Value) -> Result<String, ToolCallError> {
        self.execute(arguments, &HashMap::new()).await
    }

    async fn call_with_source_data(
        &self,
        arguments: Value,
        source_data: &HashMap<String, String>,
    ) -> Result<String, ToolCallError> {
        self.execute(arguments, source_data).await
    }
}

#[cfg(test)]
mod tests {
    use super::{normalize_definition, normalize_task_arguments, task_tool_parameters_schema};
    use async_trait::async_trait;
    use serde_json::{json, Value};

    #[test]
    fn definitions_drop_unset_members_recursively() {
        let normalized = normalize_definition(&json!({
            "subagents": [{"name": "leaf", "return_direct": true, "subagents": []}],
            "name": "root", "description": null, "return_direct": false, "max_turns": 3,
        }))
        .unwrap();
        assert_eq!(
            normalized,
            json!({"name": "root", "max_turns": 3, "subagents": [{"name": "leaf", "return_direct": true}]})
        );
        assert_eq!(
            normalize_definition(&json!({"name": "x", "subagents": []})).unwrap(),
            json!({"name": "x"})
        );
        assert!(normalize_definition(&json!({"name": ""})).is_err());
        assert!(normalize_definition(&json!({"name": "x", "extra": 1})).is_err());
        assert!(normalize_definition(&json!({"name": "x", "subagents": [{}]})).is_err());
    }

    struct RecordingInvoker(std::sync::Mutex<Vec<super::HostSubagentInvocation>>);

    #[async_trait]
    impl super::HostSubagentInvoker for RecordingInvoker {
        async fn invoke(
            &self,
            invocation: super::HostSubagentInvocation,
        ) -> Result<String, crate::ToolCallError> {
            let name = invocation.subagent_name.clone();
            self.0.lock().unwrap().push(invocation);
            Ok(format!("ran {name}"))
        }
    }

    fn host_dispatch(
        descriptors: Value,
        pass_by_reference: bool,
    ) -> (
        std::sync::Arc<RecordingInvoker>,
        std::sync::Arc<dyn crate::ToolBackend>,
    ) {
        let invoker = std::sync::Arc::new(RecordingInvoker(Default::default()));
        let tool = super::build_host_dispatch_tool(
            &descriptors,
            invoker.clone(),
            &super::DelegationState::root("lead", 3),
            pass_by_reference,
            super::HostDispatchToolOptions::default(),
        )
        .unwrap()
        .unwrap();
        (invoker, tool)
    }

    #[tokio::test]
    async fn host_dispatch_normalises_aliases_and_prepares_the_prompt() {
        let (invoker, tool) = host_dispatch(
            json!([{"name": "reviewer", "description": "Reviews", "return_direct": true}]),
            false,
        );
        assert_eq!(tool.name(), "task");
        // Nothing starts it in advance: whatever its options guess, no app declared it read-only.
        assert!(!tool.declared_read_only());
        assert!(tool.return_direct());
        assert!(!tool.requires_approval().unwrap());
        assert_eq!(
            tool.description(),
            "Delegate a task to a specialized autonomous subagent ('reviewer'). Provide subagent_name and prompt."
        );
        assert_eq!(
            tool.schema_json().unwrap(),
            task_tool_parameters_schema(&[("reviewer".into(), "Reviews".into())])
        );
        let source =
            std::collections::HashMap::from([("telemetry".to_string(), "cpu=91".to_string())]);
        let output = tool
            .call_with_source_data(
                json!({"subagent": "reviewer", "task": "Check telemetry", "context": "T-42", "x": 1}),
                &source,
            )
            .await
            .unwrap();
        assert_eq!(output, "ran reviewer");
        let invocation = invoker.0.lock().unwrap()[0].clone();
        assert_eq!(
            serde_json::to_value(&invocation).unwrap(),
            json!({
                "subagent_name": "reviewer",
                "prompt": "Check telemetry",
                "context": "T-42",
                "prepared_prompt": "Check telemetry\n\n[Source Data — telemetry]\ncpu=91",
                "source_data": {"telemetry": "cpu=91"},
                "delegation": {"depth": 1, "max_depth": 3, "chain": ["lead"]}
            })
        );
    }

    #[tokio::test]
    async fn host_dispatch_answers_unknown_and_empty_names_in_declaration_order() {
        let (invoker, tool) = host_dispatch(
            json!([{"name": "zeta", "requires_approval": true}, {"name": "alpha"}]),
            false,
        );
        assert!(!tool.return_direct());
        assert!(tool.requires_approval().unwrap());
        assert_eq!(
            tool.call(json!({"subagent_name": "missing", "prompt": "x"}))
                .await
                .unwrap(),
            "Error: Unknown subagent 'missing'. Available: zeta, alpha"
        );
        assert_eq!(
            tool.call(json!({"prompt": "x"})).await.unwrap(),
            "Error: Unknown subagent ''. Available: zeta, alpha"
        );
        assert_eq!(
            tool.call(json!("not an object")).await.unwrap_err(),
            "Subagent task arguments must be a JSON object"
        );
        assert!(invoker.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn host_dispatch_forwards_the_chain_to_the_invoker_that_refuses_a_cycle() {
        // The invoker (the C ABI's) refuses a child already in the chain with a fatal
        // subagent_cycle before the host runs anything; the dispatch forwards the chain.
        let (invoker, tool) = host_dispatch(json!([{"name": "lead"}]), false);
        tool.call(json!({"subagent_name": "lead", "prompt": "x"}))
            .await
            .unwrap();
        let calls = invoker.0.lock().unwrap();
        assert_eq!(calls[0].delegation.chain, vec!["lead".to_string()]);
    }

    #[test]
    fn a_child_run_that_was_ended_ends_the_parent_and_any_other_failure_is_read() {
        use crate::{CoreRunnerError, HostHandleAccessError, ToolCallError};
        let denied = HostHandleAccessError::Denied {
            calling_agent: "a".into(),
            target_tool: "t".into(),
            resource: "handle".into(),
            handle: "h".into(),
            callback_failure: None,
        };
        let security = CoreRunnerError::SecurityPolicyViolation(Box::new(
            crate::SecurityPolicyViolationDetails {
                target_tool: "t".into(),
                argument_path: "p".into(),
                marker: None,
                error: crate::permissions::SecurityPolicyError::TokenRevoked("x".into()),
            },
        ));
        for error in [
            CoreRunnerError::ToolExecution("broken".into()),
            CoreRunnerError::SandboxUnavailable("no engine".into()),
            security,
            CoreRunnerError::DataPlane("DataPlanePolicyViolationError: no".into()),
            CoreRunnerError::HostHandleAccess(denied),
        ] {
            let failure = super::child_failure(error.clone());
            assert!(matches!(failure, ToolCallError::Fatal(_)), "{error:?}");
        }
        for error in [
            CoreRunnerError::Other("SecurityPolicyError: x".into()),
            CoreRunnerError::LifecycleHook("FATAL: ApprovalRequired".into()),
            CoreRunnerError::HostHandleAccess(HostHandleAccessError::Cancelled),
        ] {
            let failure = super::child_failure(error.clone());
            assert!(
                matches!(failure, ToolCallError::Recoverable(_)),
                "{error:?}"
            );
        }
    }

    /// A subagent run that a cancelled tool ended ends its parent's run with a text that still says so: only the
    /// words of a tool's failure come before the mark.
    #[test]
    fn a_childs_cancellation_reaches_the_parent_behind_tool_failures_only() {
        use crate::{CoreRunnerError, HostHandleAccessError, ToolCallError};
        let mark = "StreamCancelled: execution cancelled";
        let ToolCallError::Fatal(text) =
            super::child_failure(CoreRunnerError::ToolExecution(mark.into()))
        else {
            panic!("a child's fatal tool ends the parent's run");
        };
        assert_eq!(
            CoreRunnerError::fatal_tool(text).to_string(),
            format!("ToolExecutionError: ToolExecutionError: {mark}")
        );
        let cancelled = CoreRunnerError::HostHandleAccess(HostHandleAccessError::Cancelled);
        assert_eq!(
            super::child_failure(cancelled),
            ToolCallError::Recoverable(mark.into())
        );
    }

    struct FailingInvoker(crate::ToolCallError);

    #[async_trait]
    impl super::HostSubagentInvoker for FailingInvoker {
        async fn invoke(
            &self,
            _: super::HostSubagentInvocation,
        ) -> Result<String, crate::ToolCallError> {
            Err(self.0.clone())
        }
    }

    #[tokio::test]
    async fn a_host_subagents_failure_ends_the_run_when_the_host_says_so() {
        use crate::ToolCallError;
        for failure in [
            ToolCallError::Fatal("Approval required: r".into()),
            ToolCallError::Recoverable("FatalPythonError: x".into()),
        ] {
            let tool = super::build_host_dispatch_tool(
                &json!([{"name": "a"}]),
                std::sync::Arc::new(FailingInvoker(failure.clone())),
                &super::DelegationState::root("lead", 3),
                false,
                super::HostDispatchToolOptions::default(),
            )
            .unwrap()
            .unwrap();
            let arguments = json!({"subagent_name": "a", "prompt": "x"});
            let got = tool.call_classified(arguments.clone()).await.unwrap_err();
            assert_eq!(got, failure);
            let got = tool
                .call_with_source_data(arguments, &Default::default())
                .await
                .unwrap_err();
            assert_eq!(got, failure);
        }
    }

    #[test]
    fn host_dispatch_rejects_invalid_descriptors() {
        let build = |descriptors: Value| {
            super::build_host_dispatch_tool(
                &descriptors,
                std::sync::Arc::new(RecordingInvoker(Default::default())),
                &super::DelegationState::root("lead", 3),
                false,
                super::HostDispatchToolOptions::default(),
            )
            .map(|tool| tool.is_some())
        };
        assert_eq!(build(json!([])), Ok(false));
        assert_eq!(
            build(json!([{"name": " "}])).unwrap_err(),
            "host subagent descriptors require a non-empty name"
        );
        assert_eq!(
            build(json!([{"name": "a"}, {"name": "a"}])).unwrap_err(),
            "host subagent names must be unique: duplicate 'a'"
        );
    }

    #[test]
    fn run_delegation_applies_the_nested_runs_own_depth_limit() {
        use super::{run_delegation_state, DelegationState};
        assert_eq!(
            run_delegation_state("lead", None, None).unwrap(),
            DelegationState {
                depth: 1,
                max_depth: 3,
                chain: vec!["lead".into()],
                usage_scope: None,
            }
        );
        // A root run is never refused, whatever its limit.
        assert_eq!(
            run_delegation_state("lead", None, Some(0))
                .unwrap()
                .max_depth,
            0
        );
        let forwarded = json!({"depth": 1, "max_depth": 1, "chain": ["lead"]});
        let refusal = run_delegation_state("reviewer", Some(&forwarded), None).unwrap_err();
        assert_eq!(refusal.code, "subagent_depth_exceeded");
        assert_eq!(
            refusal.message,
            "Subagent recursion depth 2 exceeded max_depth=1. Delegation chain: lead -> reviewer"
        );
        assert_eq!((refusal.depth, refusal.max_depth), (2, 1));
        // The nested run's own max_depth governs.
        assert_eq!(
            run_delegation_state("reviewer", Some(&forwarded), Some(2)).unwrap(),
            DelegationState {
                depth: 2,
                max_depth: 2,
                chain: vec!["lead".into(), "reviewer".into()],
                usage_scope: None,
            }
        );
        let cycle = run_delegation_state("lead", Some(&forwarded), Some(9)).unwrap_err();
        assert_eq!(cycle.code, "subagent_cycle");
        assert_eq!(cycle.message, "Circular subagent delegation detected: lead");
        assert_eq!(
            run_delegation_state("x", Some(&json!({"depth": "one"})), None)
                .unwrap_err()
                .code,
            "invalid_delegation"
        );
    }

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
    fn task_arguments_accept_the_names_models_send_and_ignore_extras() {
        let normalized = normalize_task_arguments(&json!({
            "subagent_type": "shard_analyst",
            "description": "Diagnose the incident",
            "context": "Use the fetched telemetry handle",
            "extra": "a field nobody declared",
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
    fn canonical_arguments_take_precedence_over_the_other_names() {
        let normalized = normalize_task_arguments(&json!({
            "subagent_name": "canonical",
            "subagent": "other",
            "prompt": "canonical prompt",
            "task": "other prompt",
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
                .map(|message| message.text())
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

    /// A child that lists a tool whose results can be cut can open the file the cut names, and only that.
    #[tokio::test]
    async fn a_child_with_grep_and_no_read_can_open_the_stored_output() {
        use ish_caps::coding_tools::ToolSelection;
        let dir = tempfile::tempdir().unwrap();
        let line = format!("needle {}\n", "x".repeat(200));
        std::fs::write(dir.path().join("big.txt"), line.repeat(200)).unwrap();
        let sandbox = ish_caps::LocalSandbox::new(dir.path().to_str().unwrap());
        let available = sandbox
            .coding_tools(&ToolSelection {
                grep: true,
                ..ToolSelection::default()
            })
            .tools;
        let mounted = |names: &[&str]| {
            let mut tools: Vec<_> = available
                .iter()
                .filter(|tool| names.contains(&tool.name()))
                .cloned()
                .collect();
            super::mount_output_readers(&mut tools);
            tools
        };
        let names = |tools: &[std::sync::Arc<dyn crate::ToolBackend>]| {
            tools
                .iter()
                .map(|tool| tool.name().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&mounted(&["read", "grep"])), ["read", "grep"]);
        assert_eq!(names(&mounted(&["bash", "grep"])), ["bash", "grep"]);
        assert_eq!(names(&mounted(&["edit"])), ["edit"]);
        let tools = mounted(&["grep"]);
        assert_eq!(names(&tools), ["grep", "read"]);
        let cut = tools[0].call(json!({"pattern": "needle"})).await.unwrap();
        let path = cut
            .split(|c: char| c.is_whitespace() || "'\"`,;[]()".contains(c))
            .map(|word| word.trim_end_matches(':')) // (a drive has one in it)
            .find(|word| {
                let path = std::path::Path::new(word);
                path.is_absolute() && path.is_file()
            })
            .expect("the cut result names its file");
        let page = tools[1].call(json!({"path": path})).await.unwrap();
        assert!(page.contains("needle"), "{page}");
        let other = dir.path().join("big.txt");
        assert!(tools[1].call(json!({"path": other})).await.is_err());

        // the model of a dispatched child sees it
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let model: std::sync::Arc<dyn crate::ModelBackend> =
            std::sync::Arc::new(ToolCaptureModel(std::sync::Arc::clone(&captured)));
        let dispatch = super::build_dispatch_tool(
            &json!([{"name": "finder", "tools": ["grep"]}]),
            &model,
            &available,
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
            .call(json!({"subagent_name": "finder", "prompt": "Find it"}))
            .await
            .unwrap();
        let captured = captured.lock().unwrap();
        assert_eq!(captured[0], ["grep", "read"]);
    }

    /// The session shows what a subagent's edit changed, as it does for its own; a failed edit has no diff.
    #[tokio::test]
    async fn a_subagents_edit_carries_its_diff_in_the_session() {
        use crate::session::tests::{call, host_with, response, text, ScriptModel, TestFactory};
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "old\n").unwrap();
        let write = |id: &str, path: &str| {
            let path = dir.path().join(path);
            let content = json!({"path": path, "content": "new\n"});
            response(None, vec![call(id, "write", content)])
        };
        let model = ScriptModel::new(vec![
            response(
                None,
                vec![call(
                    "c1",
                    "task",
                    json!({"subagent_name": "writer", "prompt": "Write it"}),
                )],
            ),
            write("w1", "a.txt"),
            write("w2", "missing/b.txt"),
            response(Some("written"), vec![]),
            response(Some("ok"), vec![]),
        ]);
        let write_tool: std::sync::Arc<dyn crate::ToolBackend> =
            std::sync::Arc::new(crate::session::tests::WriteTool);
        let shared: std::sync::Arc<dyn crate::ModelBackend> = model.clone();
        let dispatch = super::build_dispatch_tool(
            &json!([{"name": "writer", "tools": ["write"]}]),
            &shared,
            &[write_tool],
            &crate::RunnerConfig {
                // the parent's own run says it
                startup_warnings: vec![crate::types::Warning::new("said_once", "x")],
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
        let (host, _) = host_with(TestFactory::new(model, vec![dispatch]));
        let session = host.start_session(Default::default()).await.unwrap();
        let mut turn = session.prompt(text("go")).await.unwrap();
        let mut ends = Vec::new();
        while let Some(event) = turn.next().await {
            assert_ne!(event.payload["code"], "said_once", "{event:?}");
            if event.kind == "tool_end" && event.parent_tool_call_id.is_some() {
                ends.push(event.payload);
            }
        }
        assert_eq!(ends.len(), 2, "{ends:?}");
        assert_eq!(
            ends[0]["diff"],
            json!({"path": dir.path().join("a.txt"), "old_text": "old\n", "new_text": "new\n"})
        );
        assert_eq!(ends[1]["status"], "failed");
        assert!(ends[1].get("diff").is_none());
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

    mod usage {
        use crate::models::ModelError;
        use crate::runner::turn_loop::usage_test_support::{call, dollar_rates, response, Script};
        use crate::{CoreRunner, RunnerCheckpointOptions, RunnerConfig};
        use serde_json::json;
        use std::sync::Arc;
        use tokio_util::sync::CancellationToken;

        fn task(id: &str, name: &str) -> crate::types::ToolCall {
            call(id, "task", json!({"subagent_name": name, "prompt": "work"}))
        }

        fn runner(
            script: &Arc<Script>,
            definitions: serde_json::Value,
            tools: Vec<Arc<dyn crate::ToolBackend>>,
            config: RunnerConfig,
        ) -> CoreRunner {
            let model: Arc<dyn crate::ModelBackend> = script.clone();
            let dispatch = super::super::build_dispatch_tool(
                &definitions,
                &model,
                &tools,
                &config,
                0,
                Vec::new(),
                3,
                false,
                0,
            )
            .unwrap()
            .unwrap();
            CoreRunner::with_config(
                model,
                vec![dispatch],
                20,
                crate::barrier::ArtifactBarrierConfig::default(),
                config,
            )
        }

        /// parent -> analyst -> fact_checker: five model calls, one per depth and return.
        fn nested_script() -> Arc<Script> {
            Arc::new(Script::new(vec![
                Ok(response(None, vec![task("p1", "analyst")], 100, 10, 1)),
                Ok(response(None, vec![task("a1", "fact_checker")], 200, 20, 2)),
                Ok(response(Some("checked"), Vec::new(), 300, 30, 3)),
                Ok(response(Some("analysed"), Vec::new(), 400, 40, 4)),
                Ok(response(Some("final"), Vec::new(), 500, 50, 5)),
            ]))
        }

        fn nested_definitions() -> serde_json::Value {
            json!([{"name":"analyst","subagents":[{"name":"fact_checker"}]}])
        }

        #[tokio::test]
        async fn a_nested_subagents_usage_is_in_every_enclosing_runs_totals_once() {
            let script = nested_script();
            let result = runner(&script, nested_definitions(), vec![], dollar_rates())
                .run("nested".into(), None, "go".into())
                .await
                .unwrap();
            assert_eq!(result.content, "final");
            // the parent's 100 + 500, the analyst's 200 + 400 and the fact checker's 300
            assert_eq!(result.prompt_tokens, 1_500);
            assert_eq!(result.completion_tokens, 150);
            assert_eq!(result.reasoning_tokens, 15);
            assert_eq!(result.total_tokens, 1_650);
            assert_eq!(result.total_cost_usd, (1_500 + 2 * 150) as f64);
            assert!(result.cost_estimate_complete);
            // `model_usages` stays the parent's own calls, in order: positions are read against
            // the assistant messages of the parent's history, so no child's call is mixed in
            let own: Vec<(u64, f64)> = result
                .model_usages
                .iter()
                .map(|usage| (usage.prompt_tokens, usage.estimated_cost_usd.unwrap()))
                .collect();
            assert_eq!(own, vec![(100, 120.0), (500, 600.0)]);
            let assistants = result
                .history
                .iter()
                .filter(|message| message.role == "assistant")
                .count();
            assert_eq!(assistants, result.model_usages.len());
        }

        #[tokio::test]
        async fn a_checkpoint_saves_and_a_resume_returns_the_totals_with_subagents_once() {
            let dir = tempfile::tempdir().unwrap();
            let logger =
                crate::persistence::SqliteWalLogger::new(dir.path().join("runner.sqlite")).unwrap();
            let script = nested_script();
            let mut core = runner(&script, nested_definitions(), vec![], dollar_rates());
            core.config.wal_logger = Some(logger.clone());
            let options = |resume| {
                Some(RunnerCheckpointOptions {
                    run_id: "nested-run".into(),
                    resume,
                    execution_fingerprint: "fixture".into(),
                })
            };
            let first = core
                .run_with_checkpoint("t".into(), None, "go".into(), None, options(false))
                .await
                .unwrap();
            assert_eq!(first.prompt_tokens, 1_500);
            let record = logger.get_runner_checkpoint("nested-run").unwrap().unwrap();
            let state: crate::config::RunnerCheckpointStateV1 =
                serde_json::from_str(&record.state_json).unwrap();
            assert_eq!(state.prompt_tokens, 1_500);
            assert_eq!(state.completion_tokens, 150);
            assert_eq!(state.reasoning_tokens, 15);
            assert_eq!(state.total_cost_usd, 1_800.0);
            assert_eq!(state.model_usages.len(), 2);
            let resumed = core
                .run_with_checkpoint("t".into(), None, "go".into(), None, options(true))
                .await
                .unwrap();
            assert_eq!(resumed.prompt_tokens, 1_500);
            assert_eq!(resumed.total_cost_usd, 1_800.0);
            assert_eq!(script.request_count(), 5, "no model call was replayed");
        }

        #[tokio::test]
        async fn a_subagent_that_reaches_its_turn_limit_is_a_failed_call_for_the_parent() {
            let script = Arc::new(Script::new(vec![
                Ok(response(None, vec![task("p1", "worker")], 10, 1, 0)),
                Ok(response(
                    None,
                    vec![call("w1", "task", json!({}))],
                    10,
                    1,
                    0,
                )),
                Ok(response(Some("final"), Vec::new(), 10, 1, 0)),
            ]));
            let result = runner(
                &script,
                json!([{"name":"worker","max_turns":1}]),
                vec![],
                RunnerConfig::default(),
            )
            .run("limit".into(), None, "go".into())
            .await
            .unwrap();
            let answer = result
                .history
                .iter()
                .find(|message| message.tool_call_id.as_deref() == Some("p1"))
                .unwrap()
                .text();
            assert!(
                answer.contains("subagent 'worker' did not finish: it reached its turn limit"),
                "{answer}"
            );
        }

        #[tokio::test]
        async fn a_subagent_turn_cap_above_256_is_its_cap() {
            let mut replies = vec![Ok(response(None, vec![task("p1", "worker")], 10, 1, 0))];
            replies.extend((0..260).map(|i| {
                let asked = call(&format!("w{i}"), "nothing", json!({ "i": i }));
                Ok(response(None, vec![asked], 10, 1, 0))
            }));
            replies.push(Ok(response(Some("worker done"), Vec::new(), 10, 1, 0)));
            replies.push(Ok(response(Some("final"), Vec::new(), 10, 1, 0)));
            let script = Arc::new(Script::new(replies));
            let config = RunnerConfig {
                enable_circuit_breaker: false,
                ..RunnerConfig::default()
            };
            let result = runner(
                &script,
                json!([{"name":"worker","max_turns":300}]),
                vec![],
                config,
            )
            .run("limit".into(), None, "go".into())
            .await
            .unwrap();
            let answer = result
                .history
                .iter()
                .find(|message| message.tool_call_id.as_deref() == Some("p1"))
                .unwrap()
                .text();
            assert!(answer.contains("worker done"), "{answer}");
        }

        #[tokio::test]
        async fn a_parent_that_failed_on_an_unpriced_subagent_call_fails_again_on_resume() {
            let dir = tempfile::tempdir().unwrap();
            let logger =
                crate::persistence::SqliteWalLogger::new(dir.path().join("runner.sqlite")).unwrap();
            let mut unpriced = response(Some("worker answer"), Vec::new(), 200, 20, 0);
            unpriced.cached_prompt_tokens = 50;
            let script = Arc::new(Script::new(vec![
                Ok(response(None, vec![task("p1", "worker")], 100, 10, 0)),
                Ok(unpriced),
                Ok(response(Some("final"), Vec::new(), 100, 10, 0)),
            ]));
            let config = RunnerConfig {
                max_cost_usd: Some(1_000_000.0),
                cost_rate_provenance: Some(crate::types::CostRateProvenance {
                    source: "test-rate-card".into(),
                    revision: "v1".into(),
                    expires_at_unix: 4_000_000_000.0,
                }),
                wal_logger: Some(logger),
                ..dollar_rates()
            };
            let core = runner(&script, json!([{"name":"worker"}]), vec![], config);
            let options = |resume| {
                Some(RunnerCheckpointOptions {
                    run_id: "unpriced-run".into(),
                    resume,
                    execution_fingerprint: "fixture".into(),
                })
            };
            let error = core
                .run_with_checkpoint("t".into(), None, "go".into(), None, options(false))
                .await
                .expect_err("the cost cap cannot be enforced");
            assert!(error.contains("cached prompt usage"), "{error}");
            let resumed = core
                .run_with_checkpoint("t".into(), None, "go".into(), None, options(true))
                .await
                .expect_err("a resume fails the same way");
            assert!(resumed.contains("ModelUsageError"), "{resumed}");
            assert_eq!(
                script.request_count(),
                2,
                "nothing was asked after the failure"
            );
        }

        struct Refuses(crate::ToolCallError);

        #[async_trait::async_trait]
        impl crate::ToolBackend for Refuses {
            fn name(&self) -> &str {
                "refuses"
            }
            fn description(&self) -> &str {
                "fails"
            }
            fn schema_json(&self) -> Option<serde_json::Value> {
                Some(json!({"type":"object","properties":{}}))
            }
            async fn call(&self, _arguments: serde_json::Value) -> Result<String, String> {
                Err("not called".into())
            }
            async fn call_classified(
                &self,
                _arguments: serde_json::Value,
            ) -> Result<String, crate::ToolCallError> {
                Err(self.0.clone())
            }
        }

        /// What ends a child's run ends the parent's by its type: its text says nothing of it.
        #[tokio::test]
        async fn a_subagents_fatal_tool_ends_the_parents_run_and_a_refusal_does_not() {
            use crate::ToolCallError;
            for (failure, ends) in [
                (ToolCallError::Fatal("the disk is gone".into()), true),
                (ToolCallError::sandbox_unavailable("no engine"), true),
                (
                    ToolCallError::Recoverable("SecurityPolicyError: x".into()),
                    false,
                ),
                (ToolCallError::Recoverable("FATAL: x".into()), false),
            ] {
                let script = Arc::new(Script::new(vec![
                    Ok(response(None, vec![task("p1", "worker")], 1, 1, 0)),
                    Ok(response(
                        None,
                        vec![call("w1", "refuses", json!({}))],
                        1,
                        1,
                        0,
                    )),
                    Ok(response(Some("worker done"), Vec::new(), 1, 1, 0)),
                    Ok(response(Some("parent done"), Vec::new(), 1, 1, 0)),
                ]));
                let tools: Vec<Arc<dyn crate::ToolBackend>> =
                    vec![Arc::new(Refuses(failure.clone()))];
                let result = runner(
                    &script,
                    json!([{"name":"worker","tools":["refuses"]}]),
                    tools,
                    dollar_rates(),
                )
                .run("child".into(), None, "go".into())
                .await;
                assert_eq!(result.is_err(), ends, "{failure:?}: {result:?}");
            }
        }

        #[tokio::test]
        async fn a_subagent_that_fails_still_counts_what_it_used() {
            let script = Arc::new(Script::new(vec![
                Ok(response(None, vec![task("p1", "worker")], 100, 10, 1)),
                // the worker asks for a tool it does not have and its next call fails
                Ok(response(
                    None,
                    vec![call("w1", "missing_tool", json!({}))],
                    200,
                    20,
                    2,
                )),
                Err(ModelError::Other("the provider is down".into())),
                Ok(response(Some("final"), Vec::new(), 300, 30, 3)),
            ]));
            let result = runner(&script, json!([{"name":"worker"}]), vec![], dollar_rates())
                .run("failing".into(), None, "go".into())
                .await
                .unwrap();
            assert_eq!(result.content, "final");
            assert_eq!(result.prompt_tokens, 600);
            assert_eq!(result.completion_tokens, 60);
            assert_eq!(result.reasoning_tokens, 6);
            assert_eq!(result.total_cost_usd, (600 + 2 * 60) as f64);
            assert_eq!(result.model_usages.len(), 2);
        }

        /// The parent's first reply uses 600 of its 1,000 tokens; the worker's first reply uses
        /// 500, within the worker's own 1,000 but over what is left of the parent's.
        fn budget_script() -> Arc<Script> {
            Arc::new(Script::new(vec![
                Ok(response(None, vec![task("p1", "worker")], 550, 50, 0)),
                Ok(response(
                    None,
                    vec![call("w1", "missing_tool", json!({}))],
                    450,
                    50,
                    0,
                )),
                Ok(response(Some("worker done"), Vec::new(), 300, 30, 0)),
                Ok(response(Some("parent done"), Vec::new(), 100, 10, 0)),
            ]))
        }

        fn budget_config(on_exceeded: &str) -> RunnerConfig {
            RunnerConfig {
                max_total_tokens: Some(1_000),
                on_budget_exceeded: on_exceeded.into(),
                ..dollar_rates()
            }
        }

        #[tokio::test]
        async fn a_subagent_stops_at_what_is_left_of_its_parents_token_budget() {
            let script = budget_script();
            let error = runner(
                &script,
                json!([{"name":"worker"}]),
                vec![],
                budget_config("raise"),
            )
            .run("budget".into(), None, "go".into())
            .await
            .unwrap_err();
            assert!(error.contains("Token budget of 1000 exceeded"), "{error}");
            // the parent's reply and the worker's first reply: neither asks again
            assert_eq!(script.request_count(), 2);
        }

        #[tokio::test]
        async fn a_parent_that_summarizes_and_exits_stops_with_its_subagent_over_the_budget() {
            let script = budget_script();
            let result = runner(
                &script,
                json!([{"name":"worker"}]),
                vec![],
                budget_config("summarize_and_exit"),
            )
            .run("budget".into(), None, "go".into())
            .await
            .unwrap();
            assert_eq!(
                result.content,
                "Budget limit reached. Token budget of 1000 exceeded."
            );
            assert_eq!(result.stop_reason, crate::types::StopReason::EndTurn);
            assert_eq!(result.total_tokens, 1_100);
            assert_eq!(script.request_count(), 2);
        }

        #[tokio::test]
        async fn a_cost_cap_counts_what_subagents_spend() {
            // $1 a prompt token, $2 a completion token: the parent's first reply costs $650 and
            // the worker's first $550, over the parent's $1,000 but not over the worker's own.
            let script = budget_script();
            let config = RunnerConfig {
                max_cost_usd: Some(1_000.0),
                on_budget_exceeded: "raise".into(),
                cost_rate_provenance: Some(crate::types::CostRateProvenance {
                    source: "test-rate-card".into(),
                    revision: "v1".into(),
                    expires_at_unix: 4_000_000_000.0,
                }),
                ..dollar_rates()
            };
            let error = runner(&script, json!([{"name":"worker"}]), vec![], config)
                .run("budget".into(), None, "go".into())
                .await
                .unwrap_err();
            assert!(
                error.contains("Cost budget of $1000.0000 exceeded"),
                "{error}"
            );
            assert_eq!(script.request_count(), 2);
        }

        #[tokio::test]
        async fn a_subagent_whose_call_fails_after_billed_attempts_still_counts_them() {
            let script = Arc::new(Script::new(vec![
                Ok(response(None, vec![task("p1", "worker")], 100, 10, 1)),
                // every attempt of the worker's call fails; the provider billed one of them
                Err(
                    ModelError::Other("the provider is down".into()).after_billed_attempts(vec![
                        crate::models::AttemptUsage {
                            attempt: 0,
                            prompt_tokens: 200,
                            cached_prompt_tokens: 0,
                            cache_write_tokens: 0,
                            completion_tokens: 20,
                            reasoning_tokens: 2,
                            estimated_cost_usd: None,
                            reason: "overloaded".into(),
                        },
                    ]),
                ),
                Ok(response(Some("final"), Vec::new(), 300, 30, 3)),
            ]));
            let result = runner(&script, json!([{"name":"worker"}]), vec![], dollar_rates())
                .run("failing".into(), None, "go".into())
                .await
                .unwrap();
            assert_eq!(result.content, "final");
            assert_eq!(result.prompt_tokens, 100 + 200 + 300);
            assert_eq!(result.completion_tokens, 10 + 20 + 30);
            assert_eq!(result.reasoning_tokens, 1 + 2 + 3);
            assert_eq!(result.total_cost_usd, (600 + 2 * 60) as f64);
            assert!(result.cost_estimate_complete);
        }

        #[tokio::test]
        async fn an_unpriced_subagent_call_is_reported_when_the_turn_ends_by_return_direct() {
            // The worker's reply has cache tokens the run's rates cannot price, under the
            // parent's cost cap; the worker returns directly, so the parent's turn ends on it.
            let mut unpriced = response(Some("worker answer"), Vec::new(), 200, 20, 0);
            unpriced.cached_prompt_tokens = 50;
            let script = Arc::new(Script::new(vec![
                Ok(response(None, vec![task("p1", "worker")], 100, 10, 0)),
                Ok(unpriced),
            ]));
            let config = RunnerConfig {
                max_cost_usd: Some(1_000_000.0),
                cost_rate_provenance: Some(crate::types::CostRateProvenance {
                    source: "test-rate-card".into(),
                    revision: "v1".into(),
                    expires_at_unix: 4_000_000_000.0,
                }),
                ..dollar_rates()
            };
            let outcome = runner(
                &script,
                json!([{"name":"worker","return_direct":true}]),
                vec![],
                config,
            )
            .run("direct".into(), None, "go".into())
            .await;
            let error = outcome.expect_err("the parent's cost cap cannot be enforced");
            assert!(error.contains("cached prompt usage"), "{error}");
            assert_eq!(script.request_count(), 2);
        }

        #[tokio::test]
        async fn a_last_turn_subagent_over_the_budget_fails_the_run_instead_of_a_result() {
            // One allowed turn: the parent's tools run and the loop ends without another check
            // at a turn's start. The worker's reply takes the parent to 1,100 of its 1,000.
            let script = Arc::new(Script::new(vec![
                Ok(response(None, vec![task("p1", "worker")], 550, 50, 0)),
                Ok(response(Some("worker done"), Vec::new(), 450, 50, 0)),
            ]));
            let mut core = runner(
                &script,
                json!([{"name":"worker"}]),
                vec![],
                budget_config("raise"),
            );
            core.config.max_turns = 1;
            let error = core
                .run("last".into(), None, "go".into())
                .await
                .expect_err("the run spent over its budget");
            assert!(error.contains("Token budget of 1000 exceeded"), "{error}");
        }

        #[tokio::test]
        async fn a_last_turn_unpriced_subagent_call_fails_the_run_instead_of_a_result() {
            let mut unpriced = response(Some("worker answer"), Vec::new(), 200, 20, 0);
            unpriced.cached_prompt_tokens = 50;
            let script = Arc::new(Script::new(vec![
                Ok(response(None, vec![task("p1", "worker")], 100, 10, 0)),
                Ok(unpriced),
            ]));
            let config = RunnerConfig {
                max_cost_usd: Some(1_000_000.0),
                cost_rate_provenance: Some(crate::types::CostRateProvenance {
                    source: "test-rate-card".into(),
                    revision: "v1".into(),
                    expires_at_unix: 4_000_000_000.0,
                }),
                ..dollar_rates()
            };
            let mut core = runner(&script, json!([{"name":"worker"}]), vec![], config);
            core.config.max_turns = 1;
            let error = core
                .run("last".into(), None, "go".into())
                .await
                .expect_err("the parent's cost cap cannot be enforced");
            assert!(error.contains("cached prompt usage"), "{error}");
        }

        struct StopTool(CancellationToken);

        #[async_trait::async_trait]
        impl crate::ToolBackend for StopTool {
            fn name(&self) -> &str {
                "stop"
            }
            fn description(&self) -> &str {
                "cancels the run"
            }
            fn schema_json(&self) -> Option<serde_json::Value> {
                Some(json!({"type":"object","properties":{}}))
            }
            async fn call(&self, _arguments: serde_json::Value) -> Result<String, String> {
                self.0.cancel();
                Ok("stopped".into())
            }
        }

        #[tokio::test]
        async fn a_subagent_cancelled_with_its_parent_still_counts_what_it_used() {
            let cancel = CancellationToken::new();
            let script = Arc::new(Script::new(vec![
                Ok(response(None, vec![task("p1", "worker")], 100, 10, 1)),
                Ok(response(
                    None,
                    vec![call("w1", "stop", json!({}))],
                    200,
                    20,
                    2,
                )),
            ]));
            let tools: Vec<Arc<dyn crate::ToolBackend>> = vec![Arc::new(StopTool(cancel.clone()))];
            let result = runner(
                &script,
                json!([{"name":"worker","tools":["stop"]}]),
                tools,
                dollar_rates(),
            )
            .run_with_source_data_cancellable(
                "cancelled".into(),
                None,
                "go".into(),
                Default::default(),
                Some(cancel),
            )
            .await
            .unwrap();
            assert_eq!(result.stop_reason, crate::types::StopReason::Cancelled);
            assert_eq!(result.prompt_tokens, 300);
            assert_eq!(result.completion_tokens, 30);
            assert_eq!(result.reasoning_tokens, 3);
            assert_eq!(result.total_cost_usd, (300 + 2 * 30) as f64);
            assert_eq!(result.model_usages.len(), 1);
        }

        #[tokio::test]
        async fn a_task_call_cancelled_with_its_parent_gets_a_result_and_the_next_run_goes_on() {
            let cancel = CancellationToken::new();
            let script = Arc::new(Script::new(vec![
                Ok(response(None, vec![task("p1", "worker")], 100, 10, 1)),
                Ok(response(
                    None,
                    vec![call("w1", "stop", json!({}))],
                    200,
                    20,
                    2,
                )),
                Ok(response(Some("again"), Vec::new(), 10, 1, 0)),
            ]));
            let tools: Vec<Arc<dyn crate::ToolBackend>> = vec![Arc::new(StopTool(cancel.clone()))];
            let core = runner(
                &script,
                json!([{"name":"worker","tools":["stop"]}]),
                tools,
                RunnerConfig::default(),
            );
            let result = core
                .run_with_source_data_cancellable(
                    "cancelled".into(),
                    None,
                    "go".into(),
                    Default::default(),
                    Some(cancel),
                )
                .await
                .unwrap();
            assert_eq!(result.stop_reason, crate::types::StopReason::Cancelled);
            crate::history_shape::check_tool_pairing(&result.history).unwrap();
            let answer = result.history.last().unwrap();
            assert_eq!(answer.tool_call_id.as_deref(), Some("p1"));
            assert_eq!(answer.text(), crate::history_shape::UNFINISHED_CALL_RESULT);
            // The next run on that history is accepted (the script refuses an unpaired call).
            let next = core
                .run_with_history("next".into(), None, "go on".into(), Some(result.history))
                .await
                .unwrap();
            assert_eq!(next.content, "again");
        }
    }
}
