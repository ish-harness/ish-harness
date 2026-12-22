use ish_caps::coding_tools::ToolSelection;
use ish_caps::os_sandbox::LocalSandbox;
use ish_data_plane::tool_backend::ToolBackend;
use ish_engine::Agent;
use ish_models::OpenAIModel;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, PartialEq, Eq)]
struct Options {
    task: Option<String>,
    task_file: Option<String>,
    workspace: PathBuf,
    model: String,
    mode: String,
}

fn parse_options(args: impl IntoIterator<Item = String>) -> Result<Options, String> {
    let mut options = Options {
        task: None,
        task_file: None,
        workspace: std::env::current_dir().map_err(|error| error.to_string())?,
        model: std::env::var("ISH_MODEL")
            .or_else(|_| std::env::var("OPENAI_MODEL"))
            .or_else(|_| std::env::var("AZURE_AI_MODEL"))
            .unwrap_or_else(|_| "gpt-4o-mini".to_string()),
        mode: "readonly".to_string(),
    };
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "run" => {}
            "--task" => options.task = Some(args.next().ok_or("--task requires text")?),
            "--task-file" => {
                options.task_file = Some(
                    args.next()
                        .ok_or("--task-file requires a path or '-' for stdin")?,
                )
            }
            "--workspace" | "-w" => {
                options.workspace = args.next().ok_or("--workspace requires a path")?.into()
            }
            "--model" => options.model = args.next().ok_or("--model requires a value")?,
            "--mode" => options.mode = args.next().ok_or("--mode requires readonly or auto")?,
            "--help" | "-h" => return Err(help_text().to_string()),
            other => return Err(format!("unknown argument: {other}\n\n{}", help_text())),
        }
    }
    if options.task.is_some() && options.task_file.is_some() {
        return Err("provide either --task or --task-file, not both".into());
    }
    if !matches!(options.mode.as_str(), "readonly" | "auto") {
        return Err("--mode must be readonly or auto".into());
    }
    Ok(options)
}

fn help_text() -> &'static str {
    "ish — Rust headless agent runner\n\nUsage:\n  ish run --task \"Inspect this workspace\" [--model MODEL] [--workspace DIR] [--mode readonly|auto]\n  ish run --task-file TASK.md [--model MODEL] [--workspace DIR] [--mode readonly|auto]\n  cat TASK.md | ish run --task-file - [options]\n  ish code [run <prompt>|eval <jsonl>|serve-acp|serve-mcp] [options]   (coding agent and leaderboard runner; see `ish code --help`)\n  ish --version\n\nDefaults: model from ISH_MODEL, OPENAI_MODEL, AZURE_AI_MODEL, then gpt-4o-mini; mode readonly.\nCredentials: OPENAI_API_KEY, or AZURE_AI_API_KEY with OPENAI_BASE_URL set to the compatible endpoint.\nScope: one task run using the Rust agent and workspace tools. This is not ish-server and has no interactive approval mode."
}

fn read_task(options: &Options) -> Result<String, String> {
    let task = if let Some(task) = &options.task {
        task.clone()
    } else if let Some(path) = &options.task_file {
        let mut contents = String::new();
        if path == "-" {
            std::io::stdin()
                .read_to_string(&mut contents)
                .map_err(|error| format!("could not read task from stdin: {error}"))?;
        } else {
            contents = std::fs::read_to_string(path)
                .map_err(|error| format!("could not read task file '{path}': {error}"))?;
        }
        contents
    } else {
        return Err("run requires --task or --task-file <path|->".into());
    };
    if task.trim().is_empty() {
        return Err("task must not be empty".into());
    }
    Ok(task)
}

async fn run(options: Options) -> Result<(), String> {
    let task = read_task(&options)?;
    let api_key = std::env::var("OPENAI_API_KEY")
        .or_else(|_| std::env::var("AZURE_AI_API_KEY"))
        .map_err(|_| "set OPENAI_API_KEY or AZURE_AI_API_KEY".to_string())?;
    let base_url = std::env::var("OPENAI_BASE_URL")
        .unwrap_or_else(|_| "https://api.openai.com/v1".to_string());
    let model = Arc::new(OpenAIModel::new(options.model, base_url, api_key, None));
    let workspace = options.workspace.to_string_lossy().into_owned();
    let sandbox = LocalSandbox::new(&workspace);
    let tools: Vec<Arc<dyn ToolBackend>> = if options.mode == "readonly" {
        // Read-only mode mounts exactly `read`, `grep` and `glob` (B.5).
        sandbox
            .coding_tools(&ToolSelection {
                read_only_mode: true,
                ..ToolSelection::default()
            })
            .tools
    } else {
        eprintln!("ish: auto mode enables workspace writes and host-shell execution; the workspace path is not an OS filesystem boundary.");
        sandbox.agent_tools_with_eval()
    };
    let instructions = format!(
        "Complete the user's task using the workspace tools. The workspace root is: {workspace}. Treat the user's task as the only requested change. In readonly mode, do not claim to have changed files. Summarize what you inspected or changed and any checks you ran."
    );
    let agent = Agent::builder(model)
        .instructions(instructions)
        .tools(tools)
        .max_turns(20)
        .build()?;
    let result = agent.run(task).await?;
    println!("{}", result.content);
    Ok(())
}

/// The agent loop's futures are deep: the program's first thread (1 MB on Windows) overflows on a run with
/// tools and a subagent, so the runtime and its workers get a stack of their own.
const STACK_BYTES: usize = 16 * 1024 * 1024;

fn main() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(STACK_BYTES)
        .build()
        .expect("the async runtime starts");
    let main_task = std::thread::Builder::new()
        .stack_size(STACK_BYTES)
        .spawn(move || runtime.block_on(run_cli()))
        .expect("the main thread starts");
    if main_task.join().is_err() {
        std::process::exit(101);
    }
}

async fn run_cli() {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if args.first().is_some_and(|arg| arg == "code") {
        std::process::exit(ish_code::cli::main_with_args(args[1..].to_vec()).await);
    }
    if args.iter().any(|arg| arg == "--version" || arg == "-V") {
        println!("ish {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{}", help_text());
        return;
    }
    let options = match parse_options(args) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("ish: {error}");
            std::process::exit(2);
        }
    };
    if let Err(error) = run(options).await {
        eprintln!("ish: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_options, read_task};
    use std::path::PathBuf;

    fn parse(args: &[&str]) -> Result<super::Options, String> {
        parse_options(args.iter().map(|arg| (*arg).to_string()))
    }

    #[test]
    fn parses_model_workspace_and_readonly_mode() {
        let options = parse(&[
            "run",
            "--task",
            "inspect files",
            "--model",
            "example-model",
            "--workspace",
            "/tmp/project",
        ])
        .unwrap();
        assert_eq!(options.task.as_deref(), Some("inspect files"));
        assert_eq!(options.model, "example-model");
        assert_eq!(options.mode, "readonly");
        assert_eq!(options.workspace, PathBuf::from("/tmp/project"));
    }

    #[test]
    fn rejects_missing_and_conflicting_task_inputs() {
        assert!(read_task(&parse(&["run"]).unwrap()).is_err());
        assert!(parse(&["run", "--task", "x", "--task-file", "task.md"]).is_err());
    }

    #[test]
    fn accepts_auto_mode_and_task_file() {
        let options = parse(&["run", "--task-file", "-"]).unwrap();
        assert_eq!(options.task_file.as_deref(), Some("-"));
        assert_eq!(
            parse(&["run", "--mode", "auto", "--task", "edit"])
                .unwrap()
                .mode,
            "auto"
        );
        assert!(parse(&["run", "--mode", "other", "--task", "x"]).is_err());
    }
}
