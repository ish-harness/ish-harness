//! `ish code`: argument parsing and the subcommands (`run`, `settings`, `eval`, `serve-acp`, `serve-mcp`, interactive).

use crate::agent::{create_coding_agent, CodingAgent, CodingAgentOptions};
use crate::config::{IsolatedFlag, RawFlags, RunSettings};
use crate::headless;
use ish_data_plane::types::{ChatMessage, StreamEvent};
use serde_json::{json, Value};
use std::io::{self, BufRead, Read, Write};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Debug)]
pub struct Options {
    pub command: String,
    pub prompt: Option<String>,
    pub workspace: PathBuf,
    pub mode: String,
    pub output_json: bool,
    pub subagents: bool,
    pub planner: bool,
    pub skills: bool,
    pub context_tools: bool,
    pub max_turns: Option<usize>,
    pub db: Option<String>,
    pub flags: RawFlags,
    pub format: String,
}

/// Splits `--flag=value` into the flag and its value.
fn split_flag(arg: &str) -> (&str, Option<&str>) {
    match arg.split_once('=') {
        Some((flag, value)) if flag.starts_with("--") => (flag, Some(value)),
        _ => (arg, None),
    }
}

pub fn parse_options_from(args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut args = args.peekable();
    let command = if args.peek().is_some_and(|arg| !arg.starts_with('-')) {
        args.next().unwrap()
    } else {
        "code".into()
    };
    let mut prompt = if (command == "run" || command == "eval")
        && args.peek().is_some_and(|arg| !arg.starts_with('-'))
    {
        args.next()
    } else {
        None
    };
    let mut out = Options {
        command,
        prompt: None,
        workspace: std::env::current_dir().map_err(|e| e.to_string())?,
        mode: "auto".into(),
        output_json: false,
        subagents: false,
        planner: false,
        skills: false,
        context_tools: false,
        max_turns: None,
        db: None,
        flags: RawFlags::default(),
        format: "json".into(),
    };
    while let Some(arg) = args.next() {
        let (flag, inline) = split_flag(&arg);
        let mut value = |name: &str| -> Result<String, String> {
            match inline {
                Some(v) => Ok(v.to_string()),
                None => args
                    .next()
                    .ok_or_else(|| format!("{name} requires a value")),
            }
        };
        match flag {
            "--workspace" | "-w" => out.workspace = value("--workspace")?.into(),
            "--model" => out.flags.model = Some(value("--model")?),
            "--base-url" => out.flags.base_url = Some(value("--base-url")?),
            "--api-key-env" => out.flags.api_key_env = Some(value("--api-key-env")?),
            "--provider-api" => out.flags.provider_api = Some(value("--provider-api")?),
            "--effort" => out.flags.effort = Some(value("--effort")?),
            "--context-window" => out.flags.context_window = Some(value("--context-window")?),
            "--max-output-tokens" => {
                out.flags.max_output_tokens = Some(value("--max-output-tokens")?)
            }
            "--images" => out.flags.images = Some(value("--images")?),
            "--config-dir" => out.flags.config_dir = Some(value("--config-dir")?.into()),
            "--trajectory" => out.flags.trajectory = Some(value("--trajectory")?.into()),
            "--log-dir" => out.flags.log_dir = Some(value("--log-dir")?.into()),
            "--isolated" => {
                out.flags.isolated = Some(match inline {
                    None => IsolatedFlag::Detect,
                    Some("force") => IsolatedFlag::Force,
                    Some(other) => {
                        return Err(format!("--isolated accepts only =force, got '{other}'"))
                    }
                })
            }
            "--mode" => out.mode = value("--mode")?,
            "--output-format" => {
                out.output_json = match value("--output-format")?.as_str() {
                    "text" => false,
                    "json" => true,
                    _ => return Err("--output-format must be text or json".into()),
                }
            }
            "--format" => {
                out.format = value("--format")?;
                if out.format != "json" {
                    return Err("--format must be json".into());
                }
            }
            "--task-file" => {
                if out.command != "run" {
                    return Err("--task-file is only supported by the run command".into());
                }
                if prompt.is_some() {
                    return Err("provide either a run prompt or --task-file, not both".into());
                }
                let path = value("--task-file")?;
                let contents = if path == "-" {
                    let mut contents = String::new();
                    io::stdin()
                        .read_to_string(&mut contents)
                        .map_err(|error| format!("could not read task from stdin: {error}"))?;
                    contents
                } else {
                    std::fs::read_to_string(&path)
                        .map_err(|error| format!("could not read task file '{path}': {error}"))?
                };
                if contents.trim().is_empty() {
                    return Err("task input must not be empty".into());
                }
                prompt = Some(contents);
            }
            "--subagents" => out.subagents = true,
            "--no-subagents" => out.subagents = false,
            "--planner" => out.planner = true,
            "--no-planner" => out.planner = false,
            "--skills" => out.skills = true,
            "--no-skills" => out.skills = false,
            "--context-tools" => out.context_tools = true,
            "--max-turns" => {
                out.max_turns = Some(
                    value("--max-turns")?
                        .parse()
                        .map_err(|_| "invalid --max-turns")?,
                )
            }
            "--db" => out.db = Some(value("--db")?),
            "--version" | "-V" => out.command = "version".into(),
            "--help" | "-h" => out.command = "help".into(),
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    out.prompt = prompt;
    if out.command == "run" && out.prompt.is_none() {
        return Err("run requires a prompt or --task-file <path|->".into());
    }
    Ok(out)
}

/// Agent options of an invocation (the `coding` preset plus the opt-in toggles).
pub fn agent_options(options: &Options, settings: &RunSettings) -> CodingAgentOptions {
    CodingAgentOptions {
        mode: options.mode.clone(),
        planner: options.planner,
        subagents: options.subagents,
        skills: options.skills,
        context_tools: options.context_tools,
        max_turns: options.max_turns,
        context_window_tokens: settings.context_window,
        max_output_tokens: settings.max_output_tokens.map(|n| n as usize),
        isolated: settings.isolated,
        images: Some(settings.images),
        database: options.db.clone(),
        provider_key_vars: settings.api_key_env.iter().cloned().collect(),
        ..Default::default()
    }
}

pub fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn make_agent(
    options: &Options,
    model: Option<Arc<dyn ish_models::ModelBackend>>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<(CodingAgent, RunSettings), String> {
    let settings = RunSettings::resolve(&options.flags, env, std::path::Path::new("/"), true)?;
    let model = model.unwrap_or_else(|| crate::model::build_model(&settings));
    let mut coding_options = agent_options(options, &settings);
    // With `--db` the stored full tool outputs (and background-job logs) are kept beside the
    // database, in `<database file>.tool-output`, so the paths its tool results name ("full
    // output: PATH") still exist after ish exits, and the next start with the same database uses
    // the same folder. They stay owner-only, like the database file. Without `--db` (or with an
    // in-memory store) they go to a per-user temp folder removed when ish exits; nothing saved
    // then names them. A folder that cannot be used (it cannot be created, or it is a link, not
    // a folder, or another user's) is skipped with a warning, as in a headless run.
    coding_options.output_dir = options
        .db
        .as_deref()
        .and_then(headless::database_output_folder)
        .filter(|folder| match headless::prepare_kept_folder(folder, true) {
            Ok(()) => true,
            Err(reason) => {
                eprintln!(
                    "ish code: warning: {}; {}",
                    headless::kept_folder_warning(folder, &reason),
                    headless::TEMP_OUTPUTS_WARNING
                );
                false
            }
        });
    let agent = create_coding_agent(model, &options.workspace, coding_options)?;
    Ok((agent, settings))
}

#[derive(Clone)]
struct UndoCheckpoint {
    repo: PathBuf,
    stash: Option<String>,
}

fn git_output(repo: &PathBuf, args: &[&str]) -> Option<std::process::Output> {
    Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .ok()
        .filter(|output| output.status.success())
}

fn capture_undo_checkpoint(workspace: &PathBuf) -> Option<UndoCheckpoint> {
    let root_output = git_output(workspace, &["rev-parse", "--show-toplevel"])?;
    let repo = PathBuf::from(String::from_utf8_lossy(&root_output.stdout).trim());
    let status = git_output(&repo, &["status", "--porcelain"])?;
    if status.stdout.is_empty() {
        return Some(UndoCheckpoint { repo, stash: None });
    }
    let previous = git_output(&repo, &["rev-parse", "--verify", "refs/stash"])
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string());
    git_output(
        &repo,
        &[
            "stash",
            "push",
            "--include-untracked",
            "-m",
            "ish-code workspace checkpoint",
        ],
    )?;
    let latest = git_output(&repo, &["rev-parse", "--verify", "refs/stash"])
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string());
    let stash = latest.filter(|latest| previous.as_deref() != Some(latest.as_str()));
    if let Some(id) = stash.as_deref() {
        git_output(&repo, &["stash", "apply", id])?;
    }
    Some(UndoCheckpoint { repo, stash })
}

fn undo_workspace(checkpoint: Option<UndoCheckpoint>) -> Result<bool, String> {
    let Some(checkpoint) = checkpoint else {
        return Ok(false);
    };
    if git_output(&checkpoint.repo, &["status", "--porcelain"])
        .is_some_and(|out| !out.stdout.is_empty())
    {
        git_output(
            &checkpoint.repo,
            &[
                "stash",
                "push",
                "--include-untracked",
                "-m",
                "ish-code generated workspace changes",
            ],
        )
        .ok_or_else(|| "could not save current workspace changes before undo".to_string())?;
    }
    if let Some(id) = checkpoint.stash {
        git_output(&checkpoint.repo, &["stash", "apply", &id])
            .ok_or_else(|| format!("could not restore workspace checkpoint {id}"))?;
    }
    Ok(true)
}

fn trace_id() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("ish-code-{}-{now}", std::process::id())
}

async fn run_prompt(
    agent: &CodingAgent,
    prompt: &str,
    as_json: bool,
    history: Option<Vec<ChatMessage>>,
    expand_mentions: bool,
) -> Result<Vec<ChatMessage>, String> {
    let prompt = if expand_mentions {
        agent.expand_mentions(prompt)
    } else {
        prompt.to_string()
    };
    let mut on_event = |event: StreamEvent| {
        if !as_json && event.event_type == "token" {
            if let Some(text) = event.data.as_str() {
                print!("{text}");
                let _ = io::stdout().flush();
            }
        }
    };
    let result = agent
        .runner()
        .run_with_history_streaming(
            trace_id(),
            Some(agent.system_prompt().to_string()),
            prompt,
            history,
            &mut on_event,
        )
        .await?;
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?
        );
    } else if !result.content.is_empty() && !result.content.ends_with('\n') {
        println!();
    }
    Ok(result.history)
}

async fn interactive(
    agent: &CodingAgent,
    workspace: &PathBuf,
    model_name: &str,
    mut input: impl BufRead,
) -> Result<(), String> {
    println!("ish-code · {} · /help for commands", workspace.display());
    let mut history = Vec::<ChatMessage>::new();
    let mut previous: Option<Vec<ChatMessage>> = None;
    let mut undo_checkpoint: Option<UndoCheckpoint> = None;
    loop {
        let mut line = String::new();
        if input.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            break;
        }
        let prompt = line.trim();
        if prompt.is_empty() {
            continue;
        }
        let (cmd, arg) = prompt.split_once(' ').unwrap_or((prompt, ""));
        match cmd {
            "/exit" | "/quit" | "/q" => break,
            "/help" => println!(
                "/help /status /clear /compact /undo /model /context /skills /plan /history /exit"
            ),
            "/status" => println!(
                "Workspace: {}\nMessages: {}",
                workspace.display(),
                history.len()
            ),
            "/clear" => {
                history.clear();
                println!("Conversation history cleared.");
            }
            "/compact" => {
                if history.len() > 12 {
                    let remove = history.len() - 12;
                    history.drain(..remove);
                }
                println!("Retained {} recent messages.", history.len());
            }
            "/undo" => match undo_workspace(undo_checkpoint.take()) {
                Ok(true) => {
                    if let Some(old) = previous.take() {
                        history = old;
                    }
                    println!(
                        "Restored the workspace state from before the most recent agent turn."
                    );
                }
                Ok(false) => println!("Nothing to undo."),
                Err(error) => println!("Undo failed: {error}"),
            },
            "/model" => {
                if arg.is_empty() {
                    println!("Current model: {model_name}");
                } else {
                    println!("Model changes apply on restart; use --model {arg}.");
                }
            }
            "/context" => {
                for item in agent.context.list() {
                    println!("{}: {}", item.key, item.value);
                }
            }
            "/skills" => {
                let skills = agent.skills.list();
                if skills.is_empty() {
                    println!("No workspace skills found.");
                } else {
                    for (name, description) in skills {
                        println!("{name}: {description}");
                    }
                }
            }
            "/plan" => println!(
                "{}",
                agent
                    .plan
                    .as_ref()
                    .map(|plan| plan.to_markdown())
                    .filter(|text| !text.is_empty())
                    .unwrap_or_else(|| "No plan yet.".into())
            ),
            "/history" => {
                for (i, m) in history.iter().enumerate() {
                    println!(
                        "{} {}: {}",
                        i + 1,
                        m.role,
                        match m.text() {
                            text if text.is_empty() => "[tool activity]".to_string(),
                            text => text,
                        }
                    );
                }
            }
            _ => {
                undo_checkpoint = capture_undo_checkpoint(workspace);
                previous = Some(history.clone());
                history = run_prompt(agent, prompt, false, Some(history), true).await?;
            }
        }
    }
    Ok(())
}

async fn eval_jsonl(agent: &CodingAgent, path: &str) -> Result<(), String> {
    let content = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    for (i, line) in content.lines().enumerate() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let case: Value = serde_json::from_str(l).map_err(|e| format!("line {}: {e}", i + 1))?;
        let prompt = case
            .get("input")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("line {}: missing string input", i + 1))?;
        let history = run_prompt(agent, prompt, true, None, false).await?;
        let _ = history;
    }
    Ok(())
}

fn write_rpc(output: &mut impl Write, value: &Value) -> Result<(), String> {
    serde_json::to_writer(&mut *output, value).map_err(|e| e.to_string())?;
    output.write_all(b"\n").map_err(|e| e.to_string())?;
    output.flush().map_err(|e| e.to_string())
}

/// `ish code serve-mcp`: one tool, `run`, over line-delimited JSON-RPC on stdin and stdout.
async fn serve_mcp(agent: &CodingAgent) -> Result<(), String> {
    let stdin = io::stdin();
    let mut output = io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line.map_err(|e| e.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                write_rpc(
                    &mut output,
                    &json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":e.to_string()}}),
                )?;
                continue;
            }
        };
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
        let result = match method {
            "initialize" => {
                json!({"protocolVersion":ish_caps::mcp::MCP_LEGACY_VERSION,"capabilities":{"tools":{}},"serverInfo":{"name":"ish-code","version":env!("CARGO_PKG_VERSION")}})
            }
            "notifications/initialized" => continue,
            "ping" => json!({}),
            "tools/list" => {
                json!({"tools":[{"name":"run","description":"Run a coding task in the configured workspace.","inputSchema":{"type":"object","properties":{"prompt":{"type":"string"}},"required":["prompt"]}}]})
            }
            "tools/call" => {
                let prompt = params
                    .pointer("/arguments/prompt")
                    .and_then(Value::as_str)
                    .ok_or("tools/call requires arguments.prompt")?;
                let r = agent.run(prompt).await?;
                json!({"content":[{"type":"text","text":r.content}],"isError":false})
            }
            _ => {
                write_rpc(
                    &mut output,
                    &json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}}),
                )?;
                continue;
            }
        };
        if !id.is_null() {
            write_rpc(
                &mut output,
                &json!({"jsonrpc":"2.0","id":id,"result":result}),
            )?;
        }
    }
    Ok(())
}

/// Entry point of `ish code`: `args` are the arguments after `code`.
/// Returns the process exit code.
pub async fn main_with_args(args: Vec<String>) -> i32 {
    let wants_json = args
        .windows(2)
        .any(|pair| pair[0] == "--output-format" && pair[1] == "json")
        || args.iter().any(|arg| arg == "--output-format=json");
    let is_run = args.first().is_some_and(|arg| arg == "run");
    let options = match parse_options_from(args.into_iter()) {
        Ok(options) => options,
        Err(error) => {
            if is_run {
                return headless::report_usage_error(&error, wants_json);
            }
            eprintln!("ish code: {error}");
            return 2;
        }
    };
    match options.command.as_str() {
        "help" => {
            println!("{HELP}");
            return 0;
        }
        "version" => {
            println!("ish code {VERSION}");
            return 0;
        }
        "run" => return headless::run(options).await,
        "settings" => return headless::print_settings(&options),
        "serve-acp" => {
            return match crate::acp::serve_stdio(&options).await {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("ish code: {error}");
                    1
                }
            }
        }
        _ => {}
    }
    run_with_model(options, None, io::BufReader::new(io::stdin()), &process_env).await
}

/// The commands that build one agent (interactive, `eval`, `serve-mcp`) with `model` in place of
/// the provider model the settings name, the interactive session reading `input`, and `env` in
/// place of the process environment (tests).
#[doc(hidden)]
pub async fn run_with_model(
    options: Options,
    model: Option<Arc<dyn ish_models::ModelBackend>>,
    input: impl BufRead,
    env: &(dyn Fn(&str) -> Option<String> + Sync),
) -> i32 {
    let result = async {
        let (agent, settings) = make_agent(&options, model, env)?;
        let model_name = settings.model.clone();
        match options.command.as_str() {
            "eval" => {
                eval_jsonl(
                    &agent,
                    options
                        .prompt
                        .as_deref()
                        .ok_or("eval requires a JSONL path")?,
                )
                .await
            }
            "code" => interactive(&agent, &options.workspace, &model_name, input).await,
            "serve-mcp" => serve_mcp(&agent).await,
            other => Err(format!("unknown command: {other}")),
        }
    }
    .await;
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("ish code: {e}");
            1
        }
    }
}

pub const HELP: &str = "ish code [code] | run <prompt> | run --task-file <path|-> | settings | eval <jsonl> | serve-acp | serve-mcp

Headless task run (no prompts, all tools auto-run, task text passed as written):
  ish code run --task-file TASK.md --workspace DIR --model MODEL --output-format json
  cat TASK.md | ish code run --task-file - --workspace DIR --model MODEL --output-format json
  ish code settings --format json [same options as run]

Options (each has an ISH_* variable of the same meaning; the flag wins):
  --model MODEL                 ISH_MODEL (passed as given)
  --base-url URL                ISH_BASE_URL
  --api-key-env NAME            ISH_API_KEY_ENV (the name of the variable holding the key)
  --provider-api API            ISH_PROVIDER_API: chat-completions, responses, anthropic, gemini
  --effort VALUE                ISH_EFFORT
  --context-window N            ISH_CONTEXT_WINDOW
  --max-output-tokens N         ISH_MAX_OUTPUT_TOKENS
  --images on|off               ISH_IMAGES
  --config-dir PATH             ISH_CONFIG_DIR (default: a fresh folder)
  --trajectory PATH             ISH_TRAJECTORY (default: none; /logs/agent/trajectory.json when isolated)
  --log-dir PATH                ISH_LOG_DIR (default: none; /logs/agent when isolated)
  --isolated[=force]            the run is inside a container (checked), or force for a VM
Other: --workspace, -w PATH; --mode auto|ask|readonly; --output-format text|json; --max-turns N (default: none);
  --planner, --subagents, --skills, --context-tools (off by default); --db PATH; --version
Exit status: 0 finished (any stop reason), 2 bad configuration or usage, 3 provider failure, 4 context overflow, 130 interrupted.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_run_loads_task_file_and_json_mode() {
        let root = std::env::temp_dir().join(format!("ish-code-task-{}", trace_id()));
        std::fs::create_dir_all(&root).unwrap();
        let task_path = root.join("task.md");
        std::fs::write(&task_path, "Update the greeting and run its tests.\n").unwrap();
        let workspace = root.join("workspace");
        let options = parse_options_from(
            [
                "run".to_string(),
                "--task-file".to_string(),
                task_path.to_string_lossy().into_owned(),
                "--workspace".to_string(),
                workspace.to_string_lossy().into_owned(),
                "--model".to_string(),
                "test-model".to_string(),
                "--output-format".to_string(),
                "json".to_string(),
            ]
            .into_iter(),
        )
        .unwrap();
        assert_eq!(options.command, "run");
        assert_eq!(
            options.prompt.as_deref(),
            Some("Update the greeting and run its tests.\n")
        );
        assert_eq!(options.workspace, workspace);
        assert_eq!(options.flags.model.as_deref(), Some("test-model"));
        assert!(options.output_json);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn headless_run_rejects_missing_empty_and_conflicting_task_input() {
        let missing = parse_options_from(["run".into()].into_iter()).unwrap_err();
        assert!(missing.contains("run requires a prompt"));

        let root = std::env::temp_dir().join(format!("ish-code-empty-task-{}", trace_id()));
        std::fs::create_dir_all(&root).unwrap();
        let task_path = root.join("empty.md");
        std::fs::write(&task_path, " \n\t").unwrap();
        let empty = parse_options_from(
            [
                "run".into(),
                "--task-file".into(),
                task_path.to_string_lossy().into_owned(),
            ]
            .into_iter(),
        )
        .unwrap_err();
        assert!(empty.contains("must not be empty"));

        let conflict = parse_options_from(
            [
                "run".into(),
                "inline prompt".into(),
                "--task-file".into(),
                task_path.to_string_lossy().into_owned(),
            ]
            .into_iter(),
        )
        .unwrap_err();
        assert!(conflict.contains("either a run prompt or --task-file"));
        std::fs::remove_dir_all(root).unwrap();
    }

    fn run_git(root: &PathBuf, args: &[&str]) {
        let status = Command::new("git")
            .current_dir(root)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {:?} failed", args);
    }

    #[test]
    fn undo_restores_tracked_and_untracked_workspace_state() {
        let root = std::env::temp_dir().join(format!("ish-code-undo-{}", trace_id()));
        std::fs::create_dir_all(&root).unwrap();
        run_git(&root, &["init", "-q"]);
        run_git(
            &root,
            &["config", "user.email", "ish-code-test@example.invalid"],
        );
        run_git(&root, &["config", "user.name", "ish-code test"]);
        std::fs::write(root.join("tracked.txt"), "committed").unwrap();
        run_git(&root, &["add", "tracked.txt"]);
        run_git(&root, &["commit", "-qm", "initial"]);
        std::fs::write(root.join("tracked.txt"), "user edits before agent").unwrap();
        std::fs::write(root.join("existing.txt"), "untracked baseline").unwrap();

        let checkpoint = capture_undo_checkpoint(&root).expect("capture git checkpoint");
        assert_eq!(
            std::fs::read_to_string(root.join("tracked.txt")).unwrap(),
            "user edits before agent"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("existing.txt")).unwrap(),
            "untracked baseline"
        );
        std::fs::write(root.join("tracked.txt"), "agent edits").unwrap();
        std::fs::write(root.join("new.txt"), "agent file").unwrap();
        assert!(undo_workspace(Some(checkpoint)).unwrap());
        assert_eq!(
            std::fs::read_to_string(root.join("tracked.txt")).unwrap(),
            "user edits before agent"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("existing.txt")).unwrap(),
            "untracked baseline"
        );
        assert!(!root.join("new.txt").exists());
        std::fs::remove_dir_all(root).unwrap();
    }
}
