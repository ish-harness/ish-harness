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

/// What the arguments ask for.
#[derive(Debug, PartialEq, Eq)]
enum Parsed {
    Help,
    Version,
    Run(Options),
}

/// Parses the arguments of `ish` (not `ish code`), reading the default model through `env`. A flag's value is
/// never read as a flag (`--task --help` is the task `--help`).
fn parse_options(
    args: impl IntoIterator<Item = String>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Parsed, String> {
    let mut options = Options {
        task: None,
        task_file: None,
        workspace: std::env::current_dir().map_err(|error| error.to_string())?,
        model: ["ISH_MODEL", "OPENAI_MODEL", "AZURE_AI_MODEL"]
            .iter()
            .find_map(|name| env(name).filter(|value| !value.is_empty()))
            .unwrap_or_else(|| "gpt-4o-mini".to_string()),
        mode: "readonly".to_string(),
    };
    let mut args = args.into_iter().peekable();
    if args.peek().is_none() {
        return Ok(Parsed::Help);
    }
    if args.peek().is_some_and(|arg| arg == "run") {
        args.next();
    }
    while let Some(arg) = args.next() {
        match arg.as_str() {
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
            "--help" | "-h" => return Ok(Parsed::Help),
            "--version" | "-V" => return Ok(Parsed::Version),
            other => return Err(format!("unknown argument: {other}\n\n{}", help_text())),
        }
    }
    if options.task.is_some() && options.task_file.is_some() {
        return Err("provide either --task or --task-file, not both".into());
    }
    if !matches!(options.mode.as_str(), "readonly" | "auto") {
        return Err("--mode must be readonly or auto".into());
    }
    Ok(Parsed::Run(options))
}

/// The OpenAI-compatible endpoint and key of `ish run`, from the variables the model layer reads for every
/// provider call (`ish_models::config`), through `env`: the same names `ish code` uses.
fn endpoint(env: &dyn Fn(&str) -> Option<String>) -> Result<(String, String), String> {
    const PROVIDER: &str = "openai_chat";
    let (base_url, api_key) = ish_models::config::resolve_endpoint_with(PROVIDER, None, None, env);
    match ish_models::config::missing_api_key_error(PROVIDER, &base_url, &api_key) {
        Some(error) => Err(error),
        None => Ok((base_url, api_key)),
    }
}

fn help_text() -> &'static str {
    "ish — Rust headless agent runner\n\nUsage:\n  ish run --task \"Inspect this workspace\" [--model MODEL] [--workspace DIR] [--mode readonly|auto]\n  ish run --task-file TASK.md [--model MODEL] [--workspace DIR] [--mode readonly|auto]\n  cat TASK.md | ish run --task-file - [options]\n  ish code [run <prompt>|settings|eval <jsonl>|serve-acp|serve-mcp|login|logout|status|trust] [options]   (coding agent; see `ish code --help`)\n  ish --version\n\nDefaults: model from ISH_MODEL, OPENAI_MODEL, AZURE_AI_MODEL, then gpt-4o-mini; mode readonly.\nCredentials: OPENAI_API_KEY or AZURE_AI_KEY; OPENAI_BASE_URL or AZURE_AI_ENDPOINT selects an OpenAI-compatible endpoint.\nScope: one task run using the Rust agent and workspace tools. This is not ish-server and has no interactive approval mode."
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

async fn run(options: Options, task: String) -> Result<(), String> {
    let (base_url, api_key) = endpoint(&|name| std::env::var(name).ok())?;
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
    let options = match parse_options(args, &|name| std::env::var(name).ok()) {
        Ok(Parsed::Help) => {
            println!("{}", help_text());
            return;
        }
        Ok(Parsed::Version) => {
            println!("ish {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        Ok(Parsed::Run(options)) => options,
        Err(error) => {
            eprintln!("ish: {error}");
            std::process::exit(2);
        }
    };
    // A run with no usable task is a usage error, like a wrong argument.
    let task = match read_task(&options) {
        Ok(task) => task,
        Err(error) => {
            eprintln!("ish: {error}");
            std::process::exit(2);
        }
    };
    if let Err(error) = run(options, task).await {
        eprintln!("ish: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::{endpoint, parse_options, read_task, Options, Parsed};
    use std::path::PathBuf;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn parse(args: &[&str]) -> Result<Options, String> {
        match parse_options(args.iter().map(|arg| (*arg).to_string()), &no_env)? {
            Parsed::Run(options) => Ok(options),
            other => Err(format!("not a run: {other:?}")),
        }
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

    #[test]
    fn a_flag_value_is_never_read_as_a_flag() {
        assert_eq!(
            parse(&["run", "--task", "--help"]).unwrap().task.as_deref(),
            Some("--help")
        );
        assert_eq!(
            parse(&["run", "--task", "-V"]).unwrap().task.as_deref(),
            Some("-V")
        );
        let help = parse_options(["run".to_string(), "--help".to_string()], &no_env).unwrap();
        assert_eq!(help, Parsed::Help);
        let version = parse_options(["--version".to_string()], &no_env).unwrap();
        assert_eq!(version, Parsed::Version);
    }

    #[test]
    fn no_arguments_asks_for_the_help() {
        let parsed = parse_options(Vec::<String>::new(), &no_env).unwrap();
        assert_eq!(parsed, Parsed::Help);
    }

    #[test]
    fn the_default_model_skips_empty_variables() {
        let env = |name: &str| match name {
            "ISH_MODEL" => Some(String::new()),
            "OPENAI_MODEL" => Some("from-openai-model".to_string()),
            _ => None,
        };
        let parsed = parse_options(["--task".to_string(), "t".to_string()], &env).unwrap();
        let Parsed::Run(options) = parsed else {
            panic!("not a run")
        };
        assert_eq!(options.model, "from-openai-model");
    }

    #[test]
    fn the_key_and_endpoint_come_from_the_model_layers_variable_names() {
        // The names the model layer reads for every OpenAI-compatible call, and no other.
        let names = ish_models::config::api_key_env_names("openai_chat");
        assert_eq!(names, ["OPENAI_API_KEY", "AZURE_AI_KEY"]);
        let azure = |name: &str| match name {
            "AZURE_AI_KEY" => Some("fake-azure-key".to_string()),
            "AZURE_AI_ENDPOINT" => Some("https://example.invalid/openai/v1/".to_string()),
            // An empty variable does not stop the fallback to the next name.
            "OPENAI_API_KEY" => Some(String::new()),
            _ => None,
        };
        assert_eq!(
            endpoint(&azure).unwrap(),
            (
                "https://example.invalid/openai/v1".to_string(),
                "fake-azure-key".to_string()
            )
        );
        // A name the model layer does not read is not a key.
        let other = |name: &str| (name == "AZURE_AI_API_KEY").then(|| "fake".to_string());
        let error = endpoint(&other).unwrap_err();
        assert!(error.contains("OPENAI_API_KEY or AZURE_AI_KEY"), "{error}");
        let openai = |name: &str| (name == "OPENAI_API_KEY").then(|| "fake-openai-key".to_string());
        assert_eq!(
            endpoint(&openai).unwrap(),
            (
                "https://api.openai.com/v1".to_string(),
                "fake-openai-key".to_string()
            )
        );
    }

    #[test]
    fn the_help_lists_every_ish_code_command() {
        let help = super::help_text();
        let listed = help.split_once("ish code [").unwrap().1;
        let listed = listed.split_once(']').unwrap().0;
        let names = |text: &str| -> std::collections::BTreeSet<String> {
            let words = text.split(['|', '\n']).filter_map(|part| {
                let part = part.trim().trim_start_matches("ish code [code]");
                part.split_whitespace().next().map(str::to_string)
            });
            words.collect()
        };
        // The help of `ish code` itself names them before its first empty line.
        let own = ish_code::cli::HELP.split_once("\n\n").unwrap().0;
        assert_eq!(names(listed), names(&own.replace("<path|->", "<path>")));
        assert!(help.contains("AZURE_AI_KEY") && !help.contains("AZURE_AI_API_KEY"));
    }
}
