//! Coding agent assembly for `ish code`.
//!
//! The agent is the engine's `coding` preset (`ish_engine::presets`): the tools `bash`, `read`, `edit` and `write`, the
//! preset prompt plus the workspace's instruction files, no turn cap, and no planner, subagents, skills or
//! context-store tools unless asked for. The preset's configuration, prompt and tool names come from ish-engine; the
//! tools are ish-caps' (`LocalSandbox::coding_tools`); this crate adds only the terminal approval prompt of the
//! interactive `ask` mode.
use ish_caps::coding_tools::ToolSelection;
use ish_context::{ContextStore, SkillCatalog};
use ish_engine::presets::{assemble_prompt, read_workspace_instructions, Preset};
use ish_engine::{Agent, AgentBuilder, ModelBackend, PlanState, RunnerConfig, ToolBackend};
use ish_storage::{OverflowPolicy, SqliteWalLogger, WalMode};
use serde_json::{json, Value};
use std::{
    ops::Deref,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, Debug)]
pub struct CodingAgentOptions {
    pub mode: String,
    pub planner: bool,
    pub subagents: bool,
    pub skills: bool,
    /// Attach the context store's tools (`tool_toggles.context`). Off by default.
    pub context_tools: bool,
    /// `None`: no turn cap.
    pub max_turns: Option<usize>,
    pub context_window_tokens: Option<usize>,
    /// The reply limit the caller set (`--max-output-tokens`), reserved when the window is checked.
    pub max_output_tokens: Option<usize>,
    /// The host's statement that the run is inside an isolated container (`--isolated`).
    pub isolated: bool,
    /// Model accepts images (`--images`, the model table). `None`: unknown, so off.
    pub images: Option<bool>,
    pub extra_instructions: Option<String>,
    pub database: Option<String>,
    /// Names of more variables holding secrets. The shell never sees them, nor any variable
    /// holding the same value (the standard provider key variables are always removed).
    pub secret_env_vars: Vec<String>,
    /// Names of the variables ish read its model key from: removed from the shell like
    /// `secret_env_vars`, but, like the standard provider key variables, a placeholder value
    /// shorter than a real key (`ollama`, `1`) removes no other variable.
    pub provider_key_vars: Vec<String>,
    /// The session this agent serves, when one session builds a new agent for each turn: all of
    /// its turns store tool output in one folder, so a path stored in one turn is readable in the
    /// next, and again after a restart that loads the same session id. The folder is not removed
    /// when the session ends. `None`: a folder of its own for this agent.
    pub session_id: Option<String>,
    /// A folder the caller chose for the stored full tool outputs (and the background-job logs),
    /// which is kept after the run. `None`: the session's folder, else a per-user temp folder of
    /// this agent's own, removed when the agent is dropped.
    pub output_dir: Option<PathBuf>,
    /// The job controller `bash` calls run under, shared by every turn of a session host so the host lists,
    /// ends and after a restart takes over the jobs of all of them. `None`: one of the agent's own.
    pub job_controller: Option<ish_caps::jobs::JobController>,
}

// ish-setting: preset
// ish-setting: optional_tools
const PRESET: Preset = Preset::Coding;

pub struct CodingAgent {
    pub agent: Agent,
    pub workspace: PathBuf,
    pub context: ContextStore,
    pub skills: SkillCatalog,
    pub plan: Option<PlanState>,
    /// The job supervisor behind `bash`: background jobs are listed and ended through it.
    pub jobs: ish_caps::jobs::JobController,
    launcher: Arc<ish_caps::jobs::SupervisorLauncher>,
}

impl Deref for CodingAgent {
    type Target = Agent;
    fn deref(&self) -> &Self::Target {
        &self.agent
    }
}

impl CodingAgent {
    /// Calls started from now on belong to `run_id`.
    pub fn set_run_id(&self, run_id: &str) {
        self.launcher.set_run_id(Some(run_id.to_string()));
    }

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
            planner: false,
            subagents: false,
            skills: false,
            context_tools: false,
            max_turns: None,
            context_window_tokens: None,
            max_output_tokens: None,
            isolated: false,
            images: None,
            extra_instructions: None,
            database: None,
            secret_env_vars: Vec::new(),
            provider_key_vars: Vec::new(),
            session_id: None,
            output_dir: None,
            job_controller: None,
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
    let mut base_sandbox = ish_caps::LocalSandbox::new(&workspace_text)
        .with_isolated(options.isolated)
        .with_secret_env_vars(options.secret_env_vars.clone())
        .with_provider_key_vars(options.provider_key_vars.clone());
    if let Some(id) = options.session_id.as_deref() {
        base_sandbox = base_sandbox.with_session_output_dir(id);
    }
    if let Some(dir) = &options.output_dir {
        base_sandbox = base_sandbox.with_output_dir(dir.clone());
    }
    // The launcher is built here, not by the sandbox, so the run's id can be set on it and the run's
    // background jobs found again at the end.
    let launcher = Arc::new(match options.job_controller.clone() {
        Some(controller) => ish_caps::jobs::SupervisorLauncher::from_controller(controller),
        None => ish_caps::jobs::SupervisorLauncher::new(ish_caps::jobs::JobsConfig::new(
            base_sandbox.output_dir.join("jobs"),
            options.isolated,
        )),
    });
    let jobs = launcher.controller();
    let sandbox = Arc::new(base_sandbox.with_shell_launcher(launcher.clone()));
    // ish-setting: max_turns
    let mut settings = json!({"preset": PRESET.as_str()});
    if let Some(turns) = options.max_turns {
        settings["max_turns"] = json!(turns);
    }
    if let Some(window) = options.context_window_tokens {
        settings["context_window_tokens"] = json!(window);
    }
    if let Some(limit) = options.max_output_tokens {
        settings["context_max_output_tokens"] = json!(limit);
    }
    let mut config = RunnerConfig::from_json(&settings.to_string());
    if let Some(error) = config.guardrail_config_error.clone() {
        return Err(format!("ModelConfigurationError: {error}"));
    }
    config.agent_name = "ish_coder".into();
    config.resolve_source_data_in_rust = true;
    if let Some(path) = options.database.as_deref() {
        config.wal_logger = Some(SqliteWalLogger::open_with_options(
            Some(path),
            Some(WalMode::DiskSync),
            1024,
            OverflowPolicy::Block,
        )?);
    }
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

    let mut tools = workspace_tools(&sandbox, &mode)?;
    let plan = options.planner.then(PlanState::new);
    if let Some(state) = plan.clone() {
        tools.push(Arc::new(CodingPlanTool { state }));
    }
    if options.subagents {
        // One `task` tool; each child works read-only with `read`, `grep` and `glob`. The engine reports each
        // finished child as a `subagent` event, which the trajectory nests under the call.
        let read_only = sandbox
            .coding_tools(&ToolSelection {
                read_only_mode: true,
                ..ToolSelection::default()
            })
            .tools;
        let names: Vec<Value> = read_only.iter().map(|t| json!(t.name())).collect();
        let definitions = json!([
            {"name": "explorer", "description": "Reads the workspace and reports what it finds.",
             "instructions": "You are the read-only explorer subagent. Inspect the requested workspace and report findings; do not modify files.",
             "tools": names},
            {"name": "verifier", "description": "Checks a claim against the workspace and reports.",
             "instructions": "You are the read-only verifier subagent. Check the requested claim against the workspace and report; do not modify files.",
             "tools": names},
        ]);
        let dispatch = ish_engine::subagents::build_dispatch_tool(
            &definitions,
            &model,
            &read_only,
            &config,
            0,
            Vec::new(),
            3,
            false,
            0,
        )?;
        if let Some(dispatch) = dispatch {
            tools.push(dispatch);
        }
    }
    let catalog = SkillCatalog::new();
    if options.skills {
        for relative in [".agents/skills", ".ish/skills", "skills"] {
            let path = workspace.join(relative);
            if path.exists() {
                let _ = catalog.add_search_path(&path.to_string_lossy());
            }
        }
    }
    let workspace_files = read_workspace_instructions(&workspace);
    let instructions = assemble_prompt(
        PRESET,
        options.extra_instructions.as_deref(),
        &workspace_files,
    );
    let mut builder = AgentBuilder::new(Arc::clone(&model))
        .config(config)
        .name("ish_coder")
        .instructions(instructions)
        .tools(tools);
    if options.context_tools {
        builder = builder.context(context.clone());
    }
    if options.skills {
        builder = builder.skills(catalog.clone(), Some(8));
    }
    let agent = builder.build()?;
    Ok(CodingAgent {
        agent,
        workspace,
        context,
        skills: catalog,
        plan,
        jobs,
        launcher,
    })
}

/// The preset's tools bound to `sandbox`, from ish-caps. Read-only mode mounts `read`, `grep` and `glob`; in `ask`
/// mode every `bash`, `write` and `edit` call goes through the terminal approval prompt first.
fn workspace_tools(
    sandbox: &Arc<ish_caps::LocalSandbox>,
    mode: &str,
) -> Result<Vec<Arc<dyn ToolBackend>>, String> {
    // ish-setting: tools
    let selection = ToolSelection {
        read_only_mode: mode == "readonly",
        ..ToolSelection::default()
    };
    let mut mounted = sandbox.coding_tools(&selection).tools;
    sandbox.mount_output_reader(&mut mounted);
    Ok(mounted
        .into_iter()
        .map(|tool| {
            if mode == "ask" && matches!(tool.name(), "bash" | "write" | "edit") {
                Arc::new(ApprovedTool {
                    inner: tool,
                    sandbox: Arc::clone(sandbox),
                }) as Arc<dyn ToolBackend>
            } else {
                tool
            }
        })
        .collect())
}

/// Asks the person at the terminal before a mutating call runs.
struct ApprovedTool {
    inner: Arc<dyn ToolBackend>,
    sandbox: Arc<ish_caps::LocalSandbox>,
}

#[async_trait::async_trait]
impl ToolBackend for ApprovedTool {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn description(&self) -> &str {
        self.inner.description()
    }
    fn schema_json(&self) -> Option<Value> {
        self.inner.schema_json()
    }
    fn read_only(&self) -> bool {
        self.inner.read_only()
    }
    fn mutates(&self) -> bool {
        self.inner.mutates()
    }
    fn parallel_safe(&self) -> bool {
        false
    }
    async fn call(&self, args: Value) -> Result<String, String> {
        if !confirm_mutation(self.inner.name(), &self.sandbox, &args) {
            return Ok("Operation declined by the user.".into());
        }
        self.inner.call(args).await
    }
}

fn edits_of(args: &Value) -> Vec<(String, String)> {
    args.get("edits")
        .and_then(Value::as_array)
        .map(|edits| {
            edits
                .iter()
                .map(|edit| {
                    let text = |key: &str| edit.get(key).and_then(Value::as_str).unwrap_or("");
                    (
                        text("old_string").to_string(),
                        text("new_string").to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

fn confirm_mutation(tool: &str, sandbox: &ish_caps::LocalSandbox, args: &Value) -> bool {
    use std::io::{BufRead, IsTerminal, Write};

    if !std::io::stdin().is_terminal() {
        return false;
    }
    let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let preview = match tool {
        "write" => {
            let old = sandbox.read_file(path, 1, 2_000).unwrap_or_default();
            let new = args.get("content").and_then(Value::as_str).unwrap_or("");
            unified_preview(path, &old, new)
        }
        "edit" => {
            let old = sandbox.read_file(path, 1, 2_000).unwrap_or_default();
            let new = edits_of(args)
                .into_iter()
                .fold(old.clone(), |text, (from, to)| text.replacen(&from, &to, 1));
            unified_preview(path, &old, &new)
        }
        "bash" => format!(
            "Execute in workspace: {}",
            args.get("command").and_then(Value::as_str).unwrap_or("")
        ),
        _ => format!("Run {tool} with arguments: {args}"),
    };
    eprintln!("\nApproval required for {tool}:\n{preview}");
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
