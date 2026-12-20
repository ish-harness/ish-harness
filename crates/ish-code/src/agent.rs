//! Coding-specific workspace agent assembly. This module intentionally lives
//! in the `ish-code` application crate, outside the portable harness SDKs.
use ish_context::{AgentsMdMemory, ContextStore, SkillCatalog};
use ish_engine::{
    Agent, AgentBuilder, AsyncDelegationFleet, ContextOffloadConfig, ModelBackend, PlanState,
    RunnerConfig, ToolBackend,
};
use ish_storage::{OverflowPolicy, SqliteWalLogger, WalMode};
use serde_json::{json, Value};
use std::{
    ops::Deref,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

#[derive(Clone, Debug)]
pub struct CodingAgentOptions {
    pub mode: String,
    pub planner: bool,
    pub subagents: bool,
    pub max_turns: usize,
    pub context_window_tokens: Option<usize>,
    pub context_offload_bytes: usize,
    pub extra_instructions: Option<String>,
    pub database: Option<String>,
}

pub struct CodingAgent {
    pub agent: Agent,
    pub workspace: PathBuf,
    pub context: ContextStore,
    pub skills: SkillCatalog,
    pub plan: Option<PlanState>,
}

impl Deref for CodingAgent {
    type Target = Agent;
    fn deref(&self) -> &Self::Target {
        &self.agent
    }
}

impl CodingAgent {
    /// Expands safe `@path` mentions from the configured workspace into the
    /// prompt. References that are missing or resolve outside the workspace
    /// remain literal so the agent can explain them without granting access.
    pub fn expand_mentions(&self, prompt: &str) -> String {
        let mut expanded = String::with_capacity(prompt.len());
        let mut cursor = 0;
        for (start, _) in prompt.match_indices('@') {
            if start < cursor {
                continue;
            }
            expanded.push_str(&prompt[cursor..start]);
            let end = prompt[start + 1..]
                .find(char::is_whitespace)
                .map(|offset| start + 1 + offset)
                .unwrap_or(prompt.len());
            let mention = &prompt[start..end];
            let relative = &prompt[start + 1..end];
            let candidate = self.workspace.join(relative);
            let referenced = candidate
                .canonicalize()
                .ok()
                .filter(|path| path.starts_with(&self.workspace) && path.is_file())
                .and_then(|path| std::fs::read_to_string(path).ok());
            if let Some(contents) = referenced {
                expanded.push_str(&format!(
                    "Referenced workspace file {}:\n{}",
                    mention, contents
                ));
            } else {
                expanded.push_str(mention);
            }
            cursor = end;
        }
        expanded.push_str(&prompt[cursor..]);
        expanded
    }
}

impl Default for CodingAgentOptions {
    fn default() -> Self {
        Self {
            mode: "auto".into(),
            planner: true,
            subagents: true,
            max_turns: 25,
            context_window_tokens: None,
            context_offload_bytes: 10_240,
            extra_instructions: None,
            database: None,
        }
    }
}

pub fn create_coding_agent(
    model: Arc<dyn ModelBackend>,
    workspace: impl AsRef<Path>,
    options: CodingAgentOptions,
) -> Result<CodingAgent, String> {
    std::fs::create_dir_all(workspace.as_ref())
        .map_err(|e| format!("Could not create coding workspace: {e}"))?;
    let workspace = workspace.as_ref().canonicalize().map_err(|e| {
        format!(
            "Invalid coding workspace '{}': {e}",
            workspace.as_ref().display()
        )
    })?;
    let mode = match options.mode.trim().to_ascii_lowercase().as_str() {
        "auto" | "allow" => "auto",
        "ask" | "safe" => "ask",
        "readonly" => "readonly",
        _ => {
            return Err(format!(
                "Unsupported permission mode '{}'. Choose from: 'auto', 'ask', 'readonly'.",
                options.mode
            ))
        }
    }
    .to_string();
    let workspace_text = workspace.to_string_lossy().into_owned();
    let sandbox = Arc::new(ish_caps::LocalSandbox::new(&workspace_text));
    let mut config = RunnerConfig {
        agent_name: "ish_coder".into(),
        max_turns: options.max_turns,
        context_window_tokens: options.context_window_tokens,
        resolve_source_data_in_rust: true,
        ..RunnerConfig::default()
    };
    if let Some(path) = options.database.as_deref() {
        config.wal_logger = Some(SqliteWalLogger::open_with_options(
            Some(path),
            Some(WalMode::DiskSync),
            1024,
            OverflowPolicy::Block,
        )?);
    }
    config.context_offload = (options.context_offload_bytes > 0).then(|| ContextOffloadConfig {
        max_bytes: options.context_offload_bytes,
        offload_dir: workspace
            .join(".ish/artifacts")
            .to_string_lossy()
            .into_owned(),
        preview_chars: 120,
    });
    let context = ContextStore::new();
    context.set(
        "workspace",
        json!(workspace_text),
        "coding_agent",
        "Coding workspace",
        None,
    );
    context.set(
        "mode",
        json!(mode),
        "coding_agent",
        "Coding permission mode",
        None,
    );

    let mut tools = workspace_tools(Arc::clone(&sandbox), &mode);
    let plan = options.planner.then(PlanState::new);
    if let Some(state) = plan.clone() {
        tools.push(Arc::new(CodingPlanTool { state }));
    }
    let catalog = SkillCatalog::new();
    for relative in [".agents/skills", ".ish/skills", "skills"] {
        let path = workspace.join(relative);
        if path.exists() {
            let _ = catalog.add_search_path(&path.to_string_lossy());
        }
    }
    let mut instructions = String::from("You are an expert coding agent. Work only within the supplied workspace and inspect files before changing them.");
    for relative in ["AGENTS.md", "CLAUDE.md", ".agents/AGENTS.md"] {
        let path = workspace.join(relative);
        if path.is_file() {
            let memory = AgentsMdMemory::new(&path.to_string_lossy());
            let text = memory.load();
            if !text.trim().is_empty() {
                instructions.push_str("\n\n");
                instructions.push_str(&text);
            }
        }
    }
    if let Some(extra) = options
        .extra_instructions
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        instructions.push_str("\n\n");
        instructions.push_str(extra.trim());
    }
    let mut builder = AgentBuilder::new(Arc::clone(&model))
        .config(config)
        .name("ish_coder")
        .instructions(instructions)
        .context(context.clone())
        .skills(catalog.clone(), Some(8))
        .tools(tools);
    if options.subagents {
        let fleet = Arc::new(AsyncDelegationFleet::new(None)?);
        for name in ["explorer", "verifier"] {
            let child = AgentBuilder::new(Arc::clone(&model)).name(name)
                .instructions(format!("You are the read-only {name} subagent. Inspect the requested workspace and report findings; do not modify files."))
                .tool(Arc::new(CodingWorkspaceTool::new(Arc::clone(&sandbox), "read_file", false)))
                .build()?;
            fleet.register_subagent(Arc::new(child))?;
        }
        builder = builder.async_subagents(fleet);
    }
    let agent = builder.build()?;
    Ok(CodingAgent {
        agent,
        workspace,
        context,
        skills: catalog,
        plan,
    })
}

fn workspace_tools(sandbox: Arc<ish_caps::LocalSandbox>, mode: &str) -> Vec<Arc<dyn ToolBackend>> {
    let mut names = vec!["read_file", "ls", "glob", "grep", "eval_code"];
    if mode != "readonly" {
        names.extend(["write_file", "edit_file", "delete", "execute"]);
    }
    names
        .into_iter()
        .map(|name| {
            Arc::new(CodingWorkspaceTool::new(
                Arc::clone(&sandbox),
                name,
                mode == "ask" && matches!(name, "write_file" | "edit_file" | "delete" | "execute"),
            )) as Arc<dyn ToolBackend>
        })
        .collect()
}

struct CodingWorkspaceTool {
    sandbox: Arc<ish_caps::LocalSandbox>,
    name: &'static str,
    approval: bool,
}
impl CodingWorkspaceTool {
    fn new(sandbox: Arc<ish_caps::LocalSandbox>, name: &'static str, approval: bool) -> Self {
        Self {
            sandbox,
            name,
            approval,
        }
    }
}
#[async_trait::async_trait]
impl ToolBackend for CodingWorkspaceTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        match self.name {
            "read_file" => "Read a workspace file",
            "write_file" => "Write a workspace file",
            "edit_file" => "Replace text in a workspace file",
            "ls" => "List workspace files",
            "glob" => "Find workspace files by glob",
            "grep" => "Search workspace file contents",
            "delete" => "Delete a file or directory recursively within the workspace.",
            "execute" => "Execute a shell command in the workspace directory.",
            _ => "Evaluate a deterministic safe expression",
        }
    }
    fn schema_json(&self) -> Option<Value> {
        Some(match self.name {
            "read_file" => {
                json!({"type":"object","properties":{"path":{"type":"string"},"offset":{"type":"integer","minimum":1,"default":1},"limit":{"type":"integer","minimum":1,"default":2000}},"required":["path"]})
            }
            "write_file" => {
                json!({"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]})
            }
            "edit_file" => {
                json!({"type":"object","properties":{"path":{"type":"string"},"target":{"type":"string"},"replacement":{"type":"string"}},"required":["path","target","replacement"]})
            }
            "delete" => {
                json!({"type":"object","properties":{"path":{"type":"string"},"recursive":{"type":"boolean","default":true}},"required":["path"]})
            }
            "ls" => json!({"type":"object","properties":{"path":{"type":"string"}}}),
            "glob" => {
                json!({"type":"object","properties":{"pattern":{"type":"string"},"path":{"type":"string"}},"required":["pattern"]})
            }
            "grep" => {
                json!({"type":"object","properties":{"query":{"type":"string"},"path":{"type":"string","default":"."},"case_sensitive":{"type":"boolean","default":true}},"required":["query"]})
            }
            "execute" => {
                json!({"type":"object","properties":{"command":{"type":"string"},"timeout":{"type":"number","minimum":0.001,"default":30}},"required":["command"]})
            }
            _ => {
                json!({"type":"object","properties":{"code":{"type":"string"}},"required":["code"]})
            }
        })
    }
    async fn call(&self, args: Value) -> Result<String, String> {
        if self.approval && !confirm_mutation(self, &args) {
            return Ok("Operation declined by the user.".into());
        }
        let text = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or("");
        match self.name {
            "read_file" => self.sandbox.read_file(
                text("path"),
                args["offset"].as_u64().unwrap_or(1) as usize,
                args["limit"].as_u64().unwrap_or(2000) as usize,
            ),
            "write_file" => self.sandbox.write_file(text("path"), text("content")),
            "edit_file" => {
                self.sandbox
                    .edit_file(text("path"), text("target"), text("replacement"))
            }
            "delete" => self
                .sandbox
                .delete(text("path"), args["recursive"].as_bool().unwrap_or(true)),
            "ls" => self.sandbox.ls(if text("path").is_empty() {
                "."
            } else {
                text("path")
            }),
            "glob" => self.sandbox.glob(
                text("pattern"),
                if text("path").is_empty() {
                    "."
                } else {
                    text("path")
                },
            ),
            "grep" => self.sandbox.grep(
                text("query"),
                if text("path").is_empty() {
                    "."
                } else {
                    text("path")
                },
                args["case_sensitive"].as_bool().unwrap_or(true),
            ),
            "execute" => {
                let seconds = args["timeout"].as_f64().unwrap_or(30.0);
                if !seconds.is_finite() || seconds <= 0.0 {
                    return Err("timeout must be a positive finite number".into());
                }
                let result = self.sandbox.execute_process(
                    text("command"),
                    Duration::try_from_secs_f64(seconds)
                        .map_err(|e| format!("Invalid timeout: {e}"))?,
                    ish_caps::ProcessLimits::default(),
                )?;
                if result.timed_out {
                    Ok(format!("Error: Command timed out after {seconds} seconds."))
                } else {
                    let mut parts = Vec::new();
                    if !result.stdout.is_empty() {
                        parts.push(result.stdout);
                    }
                    if !result.stderr.is_empty() {
                        parts.push(format!("[stderr]: {}", result.stderr));
                    }
                    parts.push(format!("[exit_code: {}]", result.exit_code.unwrap_or(-1)));
                    Ok(parts.join("\n"))
                }
            }
            _ => Ok(ish_caps::safe_expression::evaluate(text("code"))),
        }
    }
    fn read_only(&self) -> bool {
        !matches!(self.name, "write_file" | "edit_file" | "delete" | "execute")
    }
    fn mutates(&self) -> bool {
        !self.read_only()
    }
    fn requires_approval(&self) -> Result<bool, String> {
        // `ish-code` handles approvals in its terminal tool adapter so it can
        // show a preview and continue the same run after the user responds.
        Ok(false)
    }
}

fn confirm_mutation(tool: &CodingWorkspaceTool, args: &Value) -> bool {
    use std::io::{BufRead, IsTerminal, Write};

    if !std::io::stdin().is_terminal() {
        return false;
    }
    let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let preview = match tool.name {
        "write_file" => {
            let old = tool.sandbox.read_file(path, 1, 2_000).unwrap_or_default();
            let new = args.get("content").and_then(Value::as_str).unwrap_or("");
            unified_preview(path, &old, new)
        }
        "edit_file" => {
            let old = tool.sandbox.read_file(path, 1, 2_000).unwrap_or_default();
            let target = args.get("target").and_then(Value::as_str).unwrap_or("");
            let replacement = args
                .get("replacement")
                .and_then(Value::as_str)
                .unwrap_or("");
            unified_preview(path, &old, &old.replacen(target, replacement, 1))
        }
        "delete" => format!("Delete `{path}` recursively."),
        "execute" => format!(
            "Execute in workspace: {}",
            args.get("command").and_then(Value::as_str).unwrap_or("")
        ),
        _ => format!("Run {} with arguments: {args}", tool.name),
    };
    eprintln!("\nApproval required for {}:\n{}", tool.name, preview);
    eprint!("Proceed? [y/N] ");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    let _ = std::io::stdin().lock().read_line(&mut answer);
    answer.trim().eq_ignore_ascii_case("y") || answer.trim().eq_ignore_ascii_case("yes")
}

fn unified_preview(path: &str, before: &str, after: &str) -> String {
    if before == after {
        return format!("No content changes for `{path}`.");
    }
    let mut lines = vec![
        format!("--- a/{path}"),
        format!("+++ b/{path}"),
        "@@".into(),
    ];
    lines.extend(before.lines().map(|line| format!("-{line}")));
    lines.extend(after.lines().map(|line| format!("+{line}")));
    lines.join("\n")
}

struct CodingPlanTool {
    state: PlanState,
}
#[async_trait::async_trait]
impl ToolBackend for CodingPlanTool {
    fn name(&self) -> &str {
        "update_plan"
    }
    fn description(&self) -> &str {
        "Create or update the execution plan"
    }
    fn schema_json(&self) -> Option<Value> {
        Some(ish_engine::update_plan_tool_parameters_schema())
    }
    async fn call(&self, args: Value) -> Result<String, String> {
        let values = args
            .get("steps")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        self.state.update_steps_from_values(&values);
        Ok(values
            .iter()
            .enumerate()
            .map(|(i, v)| {
                format!(
                    "{}. [{}] {}",
                    i + 1,
                    v["status"].as_str().unwrap_or("pending"),
                    v["title"]
                        .as_str()
                        .or_else(|| v["description"].as_str())
                        .unwrap_or("Step")
                )
            })
            .collect::<Vec<_>>()
            .join("\n"))
    }
    fn read_only(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod preview_tests {
    use super::{create_coding_agent, unified_preview, CodingAgentOptions};
    use std::sync::Arc;

    #[test]
    fn approval_preview_contains_removed_and_added_lines() {
        let preview = unified_preview("notes.txt", "old\n", "new\n");
        assert!(preview.contains("--- a/notes.txt"));
        assert!(preview.contains("-old"));
        assert!(preview.contains("+new"));
    }

    #[test]
    fn prompt_expands_only_files_inside_workspace() {
        let root = std::env::temp_dir().join(format!("ish-code-mentions-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("notes.txt"), "local note").unwrap();
        let outside = root.parent().unwrap().join("ish-code-outside.txt");
        std::fs::write(&outside, "outside note").unwrap();
        let coding_agent = create_coding_agent(
            Arc::new(ish_models::MockModel::new(Vec::new())),
            &root,
            CodingAgentOptions {
                planner: false,
                subagents: false,
                ..CodingAgentOptions::default()
            },
        )
        .unwrap();
        let expanded = coding_agent.expand_mentions("Read @notes.txt and @../ish-code-outside.txt");
        assert!(expanded.contains("local note"));
        assert!(expanded.contains("@../ish-code-outside.txt"));
        std::fs::remove_file(outside).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
}
