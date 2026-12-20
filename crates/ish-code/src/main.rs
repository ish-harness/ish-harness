use ish_code::agent::{create_coding_agent, CodingAgent, CodingAgentOptions};
use ish_data_plane::types::{ChatMessage, StreamEvent};
use ish_models::OpenAIModel;
use serde_json::{json, Value};
use std::io::{self, BufRead, Read, Write};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug)]
struct Options {
    command: String,
    prompt: Option<String>,
    workspace: PathBuf,
    model: String,
    mode: String,
    output_json: bool,
    subagents: bool,
    planner: bool,
    max_turns: usize,
    db: Option<String>,
}

fn parse_options() -> Result<Options, String> {
    parse_options_from(std::env::args().skip(1))
}

fn parse_options_from(args: impl Iterator<Item = String>) -> Result<Options, String> {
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
        model: std::env::var("ISH_MODEL")
            .or_else(|_| std::env::var("OPENAI_MODEL"))
            .or_else(|_| std::env::var("AZURE_AI_MODEL"))
            .unwrap_or_else(|_| "gpt-4o-mini".into()),
        mode: "auto".into(),
        output_json: false,
        subagents: true,
        planner: true,
        max_turns: 25,
        db: None,
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--workspace" | "-w" => {
                out.workspace = args.next().ok_or("--workspace requires a path")?.into()
            }
            "--model" => out.model = args.next().ok_or("--model requires a value")?,
            "--mode" => {
                out.mode = args
                    .next()
                    .ok_or("--mode requires auto, ask, or readonly")?
            }
            "--output-format" => {
                out.output_json = match args.next().as_deref() {
                    Some("text") => false,
                    Some("json") => true,
                    _ => return Err("--output-format must be text or json".into()),
                }
            }
            "--task-file" => {
                if out.command != "run" {
                    return Err("--task-file is only supported by the run command".into());
                }
                if prompt.is_some() {
                    return Err("provide either a run prompt or --task-file, not both".into());
                }
                let path = args
                    .next()
                    .ok_or("--task-file requires a path or '-' for stdin")?;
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
            "--max-turns" => {
                out.max_turns = args
                    .next()
                    .ok_or("--max-turns requires a number")?
                    .parse()
                    .map_err(|_| "invalid --max-turns")?
            }
            "--db" => out.db = Some(args.next().ok_or("--db requires a path")?),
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

fn make_agent(options: &Options) -> Result<CodingAgent, String> {
    let api_key = std::env::var("OPENAI_API_KEY")
        .or_else(|_| std::env::var("AZURE_AI_API_KEY"))
        .map_err(|_| {
            "Set OPENAI_API_KEY or AZURE_AI_API_KEY before starting ish-code".to_string()
        })?;
    let base_url =
        std::env::var("OPENAI_BASE_URL").unwrap_or_else(|_| "https://api.openai.com/v1".into());
    let model = Arc::new(OpenAIModel::new(
        options.model.clone(),
        base_url,
        api_key,
        0.2,
    ));
    create_coding_agent(
        model,
        &options.workspace,
        CodingAgentOptions {
            mode: options.mode.clone(),
            planner: options.planner,
            subagents: options.subagents,
            max_turns: options.max_turns,
            database: options.db.clone(),
            ..Default::default()
        },
    )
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
) -> Result<Vec<ChatMessage>, String> {
    let prompt = agent.expand_mentions(prompt);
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
) -> Result<(), String> {
    println!("ish-code · {} · /help for commands", workspace.display());
    let stdin = io::stdin();
    let mut history = Vec::<ChatMessage>::new();
    let mut previous: Option<Vec<ChatMessage>> = None;
    let mut undo_checkpoint: Option<UndoCheckpoint> = None;
    loop {
        let mut line = String::new();
        if stdin.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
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
                        m.content.as_deref().unwrap_or("[tool activity]")
                    );
                }
            }
            _ => {
                undo_checkpoint = capture_undo_checkpoint(workspace);
                previous = Some(history.clone());
                history = run_prompt(agent, prompt, false, Some(history)).await?;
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
        let history = run_prompt(agent, prompt, true, None).await?;
        let _ = history;
    }
    Ok(())
}

fn write_rpc(output: &mut impl Write, value: &Value) -> Result<(), String> {
    serde_json::to_writer(&mut *output, value).map_err(|e| e.to_string())?;
    output.write_all(b"\n").map_err(|e| e.to_string())?;
    output.flush().map_err(|e| e.to_string())
}

async fn serve_protocol(agent: &CodingAgent, protocol: &str) -> Result<(), String> {
    let stdin = io::stdin();
    let mut output = io::stdout().lock();
    let mut session_id = format!("ish-code-{}", std::process::id());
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
        let result = if protocol == "mcp" {
            match method {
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
            }
        } else {
            match method {
                "initialize" => {
                    json!({"protocolVersion":"0.2.0","capabilities":{"loadSession":false,"promptCapabilities":{"image":false,"audio":false}},"serverInfo":{"name":"ish-code","version":env!("CARGO_PKG_VERSION")}})
                }
                "session/new" => {
                    session_id = format!("ish-code-{}-{}", std::process::id(), trace_id());
                    json!({"sessionId":session_id})
                }
                "session/prompt" => {
                    let prompt = params
                        .get("prompt")
                        .and_then(Value::as_str)
                        .or_else(|| params.pointer("/prompt/0/text").and_then(Value::as_str))
                        .ok_or("session/prompt requires prompt text")?;
                    let r = agent.run(prompt).await?;
                    json!({"sessionId":session_id,"stopReason":"end_turn","content":[{"type":"text","text":r.content}]})
                }
                "session/cancel" => json!({}),
                _ => {
                    write_rpc(
                        &mut output,
                        &json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}}),
                    )?;
                    continue;
                }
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

#[tokio::main]
async fn main() {
    let result = async {
        let options = parse_options()?;
        if options.command == "help" {
            println!("ish-code [code] | run <prompt> | run --task-file <path|-> | eval <jsonl> | serve-acp | serve-mcp\n\nHeadless task run:\n  ish-code run --task-file TASK.md --workspace DIR --model MODEL --mode auto --output-format json\n  cat TASK.md | ish-code run --task-file - --workspace DIR --model MODEL --output-format json\n\nOptions:\n  --workspace, -w PATH\n  --model MODEL (or ISH_MODEL / OPENAI_MODEL / AZURE_AI_MODEL)\n  --mode auto|ask|readonly\n  --task-file PATH|-, --output-format text|json\n  --subagents/--no-subagents, --planner/--no-planner\n  --max-turns N, --db PATH");
            return Ok(());
        }
        let agent = make_agent(&options)?;
        match options.command.as_str() {
            "run" => {
                let _ = run_prompt(&agent, options.prompt.as_deref().ok_or("run requires a prompt")?, options.output_json, None).await?;
                Ok(())
            }
            "eval" => eval_jsonl(&agent, options.prompt.as_deref().ok_or("eval requires a JSONL path")?).await,
            "code" => interactive(&agent, &options.workspace, &options.model).await,
            "serve-acp" => serve_protocol(&agent, "acp").await,
            "serve-mcp" => serve_protocol(&agent, "mcp").await,
            other => Err(format!("unknown command: {other}")),
        }
    }.await;
    if let Err(e) = result {
        eprintln!("ish-code: {e}");
        std::process::exit(1);
    }
}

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
        assert_eq!(options.model, "test-model");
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
