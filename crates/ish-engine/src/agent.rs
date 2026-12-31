use crate::plan::{assemble_system_prompt, DEFAULT_AGENT_SYSTEM_PROMPT};
use crate::{AsyncDelegationFleet, CoreRunner, ModelBackend, RunnerConfig, ToolBackend};
use ish_context::{ContextStore, MemoryStore, SkillCatalog};
use ish_data_plane::types::AgentResult;
use std::collections::HashSet;
use std::ops::Deref;
use std::sync::Arc;
use uuid::Uuid;

/// Builder for a composed Rust agent.
///
/// This layer wires the shared context, memory, and skill tools into a
/// [`CoreRunner`]. Advanced runtime controls remain available through
/// [`RunnerConfig`] and the underlying runner.
pub struct AgentBuilder {
    model: Arc<dyn ModelBackend>,
    config: RunnerConfig,
    instructions: String,
    tools: Vec<Arc<dyn ToolBackend>>,
    /// The sandbox apart from this machine the agent works in.
    apart: Option<ish_caps::backend::SeparateSandbox>,
    /// How many sandboxes it was given: it works in one.
    sandboxes: usize,
    context: Option<ContextStore>,
    memory: Option<MemoryStore>,
    skills: Option<(SkillCatalog, Option<usize>)>,
    delegation_fleet: Option<Arc<AsyncDelegationFleet>>,
}

impl AgentBuilder {
    pub fn new(model: Arc<dyn ModelBackend>) -> Self {
        Self {
            model,
            config: RunnerConfig::default(),
            instructions: String::new(),
            tools: Vec::new(),
            apart: None,
            sandboxes: 0,
            context: None,
            memory: None,
            skills: None,
            delegation_fleet: None,
        }
    }

    /// Replace the runner configuration. Every option available on
    /// [`RunnerConfig`] can be set or overridden here.
    pub fn config(mut self, config: RunnerConfig) -> Self {
        self.context = config.context_store.clone();
        self.config = config;
        self
    }

    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.config.agent_name = name.into();
        self
    }

    pub fn instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = instructions.into();
        self
    }

    pub fn max_turns(mut self, max_turns: usize) -> Self {
        self.config.max_turns = max_turns;
        self
    }

    pub fn tool(mut self, tool: Arc<dyn ToolBackend>) -> Self {
        self.tools.push(tool);
        self
    }

    pub fn tools(mut self, tools: impl IntoIterator<Item = Arc<dyn ToolBackend>>) -> Self {
        self.tools.extend(tools);
        self
    }

    /// Attach the built-in tools (`bash`, `read`, `edit`, `write`, `grep`, `glob`, `ls`, `delete`)
    /// bound to `sandbox`. An agent works in one sandbox: a second one is an error of [`Self::build`].
    pub fn sandbox(mut self, sandbox: impl Into<ish_caps::Sandbox>) -> Self {
        let sandbox = self.works_in(sandbox.into());
        self.tools.extend(sandbox.agent_tools());
        self
    }

    /// Attach the built-in tools of [`sandbox`](Self::sandbox) plus restricted `eval_code`.
    pub fn sandbox_with_eval(mut self, sandbox: impl Into<ish_caps::Sandbox>) -> Self {
        let sandbox = self.works_in(sandbox.into());
        self.tools.extend(sandbox.agent_tools_with_eval());
        self
    }

    fn works_in(&mut self, sandbox: ish_caps::Sandbox) -> ish_caps::Sandbox {
        self.sandboxes += 1;
        self.apart = sandbox.separate().cloned();
        sandbox
    }

    /// Attach shared JSON context and mount its model-callable Blackboard
    /// tools. Accepted tool results are also published to this store.
    pub fn context(mut self, context: ContextStore) -> Self {
        self.config.context_store = Some(context.clone());
        self.context = Some(context);
        self
    }

    /// Attach scoped memory, mount search/save tools, and include its compact
    /// key summary in the system instructions.
    pub fn memory(mut self, memory: MemoryStore) -> Self {
        self.memory = Some(memory);
        self
    }

    /// Attach a progressive-disclosure skill catalog and mount search, read,
    /// and activation tools. `max_active` bounds the active skill set.
    pub fn skills(mut self, catalog: SkillCatalog, max_active: Option<usize>) -> Self {
        self.skills = Some((catalog, max_active));
        self
    }

    /// Attach named child agents and mount the asynchronous delegation tools.
    pub fn async_subagents(mut self, fleet: Arc<AsyncDelegationFleet>) -> Self {
        self.delegation_fleet = Some(fleet);
        self
    }

    pub fn build(mut self) -> Result<Agent, String> {
        if self.sandboxes > 1 {
            return Err("an agent works in one sandbox, and a second one was given".into());
        }
        let context = self.context.or_else(|| self.config.context_store.clone());
        let mut tools = self.tools;
        if let Some(context) = context {
            tools.extend(crate::native_agent_tools::context_agent_tools(
                context,
                self.config.agent_name.clone(),
            ));
        }

        let mut instructions = if self.instructions.is_empty() {
            DEFAULT_AGENT_SYSTEM_PROMPT.to_string()
        } else {
            self.instructions
        };
        if let Some(memory) = self.memory {
            tools.extend(crate::native_agent_tools::memory_agent_tools(
                memory.clone(),
            ));
            let memory_block = memory.get_system_prompt_block();
            if !memory_block.is_empty() {
                instructions.push_str("\n\n");
                instructions.push_str(&memory_block);
            }
        }
        if let Some((catalog, max_active)) = self.skills {
            tools.extend(crate::native_agent_tools::skill_agent_tools(
                catalog.clone(),
                max_active,
            ));
            let skill_block = catalog.get_catalog_prompt(40);
            if !skill_block.is_empty() {
                instructions.push_str("\n\n");
                instructions.push_str(&skill_block);
            }
        }
        if let Some(fleet) = self.delegation_fleet {
            tools.extend(fleet.tools());
        }

        let mut names = HashSet::with_capacity(tools.len());
        for tool in &tools {
            if !names.insert(tool.name().to_string()) {
                return Err(format!(
                    "Duplicate tool name '{}'; tool names must be unique.",
                    tool.name()
                ));
            }
        }

        let mut system_prompt = assemble_system_prompt(&instructions, &[], &[], None);
        if let Some(sandbox) = &self.apart {
            crate::workplace::work_apart(sandbox, &mut self.config, &mut system_prompt);
        }
        let runner = CoreRunner::with_config(
            self.model,
            tools,
            self.config.max_turns,
            self.config.artifact_barrier.clone().unwrap_or_default(),
            self.config,
        );
        Ok(Agent {
            runner,
            system_prompt,
        })
    }
}

/// High-level Rust agent composed from shared runtime primitives.
pub struct Agent {
    runner: CoreRunner,
    system_prompt: String,
}

impl Agent {
    pub fn builder(model: Arc<dyn ModelBackend>) -> AgentBuilder {
        AgentBuilder::new(model)
    }

    pub fn runner(&self) -> &CoreRunner {
        &self.runner
    }

    pub fn system_prompt(&self) -> &str {
        &self.system_prompt
    }

    pub async fn run(&self, user_prompt: impl Into<String>) -> Result<AgentResult, String> {
        self.run_with_trace_id(Uuid::new_v4().to_string(), user_prompt)
            .await
    }

    pub async fn run_with_trace_id(
        &self,
        trace_id: impl Into<String>,
        user_prompt: impl Into<String>,
    ) -> Result<AgentResult, String> {
        self.runner
            .run(
                trace_id.into(),
                Some(self.system_prompt.clone()),
                user_prompt.into(),
            )
            .await
    }

    pub async fn stream(
        &self,
        user_prompt: impl Into<String>,
        on_event: &mut (dyn FnMut(crate::types::StreamEvent) + Send),
    ) -> Result<AgentResult, String> {
        self.runner
            .run_with_history_streaming(
                Uuid::new_v4().to_string(),
                Some(self.system_prompt.clone()),
                user_prompt.into(),
                None,
                on_event,
            )
            .await
    }
}

impl Deref for Agent {
    type Target = CoreRunner;

    fn deref(&self) -> &Self::Target {
        &self.runner
    }
}

#[cfg(test)]
mod tests {
    use super::Agent;
    use crate::{models::MockModel, types::ModelResponse};
    use async_trait::async_trait;
    use ish_context::{ContextStore, MemoryStore, SkillCatalog};
    use ish_data_plane::types::ToolCall;
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    struct CapturingHostModel {
        requests: Arc<Mutex<Vec<crate::models::HostModelRequest>>>,
    }

    #[async_trait]
    impl crate::models::HostModelCallback for CapturingHostModel {
        async fn generate(
            &self,
            request: crate::models::HostModelRequest,
        ) -> Result<ModelResponse, String> {
            self.requests.lock().unwrap().push(request);
            Ok(response(Some("host model response"), vec![]))
        }
    }

    #[tokio::test]
    async fn rust_agent_uses_shared_host_model_backend_for_run_and_stream() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let model = Arc::new(crate::models::HostModelBackend::with_options(
            Arc::new(CapturingHostModel {
                requests: requests.clone(),
            }),
            json!({"temperature": 0.25, "name": "host-fixture"}),
        ));
        let agent = Agent::builder(model)
            .instructions("Use the shared Rust runner.")
            .build()
            .unwrap();

        let result = agent.run("Rust callback run").await.unwrap();
        assert_eq!(result.content, "host model response");
        let mut streamed_events = Vec::new();
        let streamed = agent
            .stream("Rust callback stream", &mut |event| {
                streamed_events.push(event)
            })
            .await
            .unwrap();
        assert_eq!(streamed.content, "host model response");
        assert!(!streamed_events.is_empty());

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            Some(requests[0].messages.last().unwrap().text())
                .filter(|t| !t.is_empty())
                .as_deref(),
            Some("Rust callback run")
        );
        assert_eq!(
            Some(requests[1].messages.last().unwrap().text())
                .filter(|t| !t.is_empty())
                .as_deref(),
            Some("Rust callback stream")
        );
        assert!(requests.iter().all(|request| request.tools.is_empty()));
        assert!(requests
            .iter()
            .all(|request| request.options["temperature"] == 0.25));
        assert!(requests
            .iter()
            .all(|request| request.options["name"] == "host-fixture"));
    }

    fn response(content: Option<&str>, tool_calls: Vec<ToolCall>) -> ModelResponse {
        ModelResponse {
            content: content.map(str::to_owned),
            tool_calls,
            prompt_tokens: 10,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: 5,
            reasoning_tokens: 0,
            total_tokens: 15,
            latency_ms: 0.0,
            provider: Some("mock".into()),
            model: Some("mock".into()),
            estimated_cost_usd: None,
            cost_rate_provenance: None,
        }
    }

    #[tokio::test]
    async fn builder_mounts_context_memory_and_progressive_skill_tools() {
        let context = ContextStore::new();
        let memory = MemoryStore::new();
        memory.store("agent", "case-policy", "Check invoice totals.");
        let skills = SkillCatalog::new();
        skills.register(
            "invoice-review",
            "Review invoice evidence.",
            "Compare invoice and purchase order totals.",
        );
        let model = Arc::new(MockModel::new(vec![
            response(
                None,
                vec![ToolCall {
                    id: "write-context-1".into(),
                    name: "write_context".into(),
                    arguments: json!({"key":"case_status","value":"under_review"}),
                }],
            ),
            response(Some("Status saved."), vec![]),
        ]));

        let agent = Agent::builder(model)
            .name("reviewer")
            .context(context.clone())
            .memory(memory)
            .skills(skills, Some(2))
            .build()
            .unwrap();

        for tool in [
            "blackboard",
            "write_context",
            "read_context",
            "list_context",
            "grep_context",
            "read_context_slice",
            "recall_memory",
            "persist_memory",
            "search_skills",
            "read_skill",
            "activate_skill",
        ] {
            assert!(agent.runner().tools.contains_key(tool), "missing {tool}");
        }
        assert!(agent.system_prompt().contains("case-policy"));
        assert!(agent.system_prompt().contains("invoice-review"));

        let result = agent.run("Save the case status.").await.unwrap();
        assert_eq!(result.content, "Status saved.");
        assert_eq!(
            context.get("case_status").unwrap().value,
            json!("under_review")
        );
    }

    #[tokio::test]
    async fn builder_mounts_rust_local_sandbox_tools() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("notes.txt"),
            "Rust sandbox tools are mounted.\n",
        )
        .unwrap();
        let sandbox = ish_caps::os_sandbox::LocalSandbox::new(dir.path().to_str().unwrap());
        let model = Arc::new(MockModel::new(vec![
            response(
                None,
                vec![ToolCall {
                    id: "read-1".into(),
                    name: "read".into(),
                    arguments: json!({"path":"notes.txt"}),
                }],
            ),
            response(
                Some("The file confirms the sandbox tools are mounted."),
                vec![],
            ),
        ]));

        let agent = Agent::builder(model).sandbox(&sandbox).build().unwrap();
        let result = agent.run("Read notes.txt.").await.unwrap();

        assert_eq!(
            result.content,
            "The file confirms the sandbox tools are mounted."
        );
        assert_eq!(result.tool_calls_count, 1);

        let eval_agent = Agent::builder(Arc::new(MockModel::new(vec![response(
            Some("ready"),
            vec![],
        )])))
        .sandbox_with_eval(&sandbox)
        .build()
        .unwrap();
        assert!(eval_agent.runner().tools.contains_key("eval_code"));
    }
}
