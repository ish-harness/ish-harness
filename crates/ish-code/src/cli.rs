//! `ish code`: argument parsing and the subcommands (`run`, `settings`, `eval`, `serve-acp`, `serve-mcp`, interactive).

use crate::agent::{create_coding_agent, CodingAgent, CodingAgentOptions};
use crate::config::{IsolatedFlag, RawFlags, RunSettings};
use crate::headless;
use ish_caps::confine::SandboxMode;
use ish_data_plane::types::{ChatMessage, StreamEvent};
use serde_json::{json, Value};
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Debug)]
pub struct Options {
    pub command: String,
    pub prompt: Option<String>,
    pub workspace: PathBuf,
    pub mode: String,
    /// `--mode` was given.
    pub mode_given: bool,
    pub output_json: bool,
    pub subagents: bool,
    pub planner: bool,
    pub skills: bool,
    pub context_tools: bool,
    pub max_turns: Option<usize>,
    pub db: Option<String>,
    pub flags: RawFlags,
    pub format: String,
    /// `serve-acp --login`: the client runs the server's command line this way to sign in.
    pub login: bool,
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
    if !COMMANDS.contains(&command.as_str()) {
        return Err(format!("unknown command: {command} (see ish code --help)"));
    }
    // `run` takes its prompt (`eval` its JSONL path) as its one argument that is not an option,
    // wherever it stands among the options.
    let takes_operand = command == "run" || command == "eval";
    let mut prompt: Option<String> = None;
    let mut task_file = false;
    let mut out = Options {
        command,
        prompt: None,
        workspace: std::env::current_dir().map_err(|e| e.to_string())?,
        mode: "auto".into(),
        mode_given: false,
        output_json: false,
        subagents: false,
        planner: false,
        skills: false,
        context_tools: false,
        max_turns: None,
        db: None,
        flags: RawFlags::default(),
        format: "json".into(),
        login: false,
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
            "--models" => out.flags.models.push(value("--models")?),
            "--login" => out.login = true,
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
            "--sandbox" => out.flags.sandbox = Some(value("--sandbox")?),
            "--sandbox-image" => out.flags.sandbox_image = Some(value("--sandbox-image")?),
            "--mode" => {
                out.mode = crate::agent::permission_mode(&value("--mode")?)?.to_string();
                out.mode_given = true;
            }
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
                task_file = true;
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
            "--planner" => out.planner = true,
            "--skills" => out.skills = true,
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
            operand if takes_operand && !operand.starts_with('-') && inline.is_none() => {
                if task_file {
                    return Err("provide either a run prompt or --task-file, not both".into());
                }
                if prompt.is_some() {
                    return Err(format!("unexpected argument: {operand}"));
                }
                prompt = Some(operand.to_string());
            }
            // not repeated: it may be the key
            _ if matches!(out.command.as_str(), "login" | "logout" | "status")
                && !flag.starts_with('-') =>
            {
                return Err(format!(
                    "{} takes no argument but flags; `ish code login` asks for the key",
                    out.command
                ))
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if out.command == "run" {
        match prompt.as_deref() {
            None => return Err("run requires a prompt or --task-file <path|->".into()),
            Some(text) if text.trim().is_empty() => {
                return Err("task input must not be empty".into())
            }
            Some(_) => {}
        }
    }
    if out.login && out.command != "serve-acp" {
        return Err("--login is only supported by serve-acp".into());
    }
    out.prompt = prompt;
    Ok(out)
}

/// The subcommands of `ish code` (`code` is the interactive session, the default).
const COMMANDS: &[&str] = &[
    "code",
    "run",
    "settings",
    "eval",
    "serve-acp",
    "serve-mcp",
    "login",
    "logout",
    "status",
];

/// The confinement of an invocation's commands: what the caller chose, else on for the sessions of a person or a
/// client and off for one-shot runs, whose place (a container, a CI job) is the caller's to confine.
pub fn sandbox_mode(options: &Options, settings: &RunSettings) -> SandboxMode {
    settings.sandbox.unwrap_or(match options.command.as_str() {
        "code" | "serve-acp" | "serve-mcp" => SandboxMode::Workspace,
        _ => SandboxMode::Off,
    })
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
        sandbox: sandbox_mode(options, settings),
        container: None,
        own_folders: own_folders(options, settings),
        images: Some(settings.images),
        database: options.db.clone(),
        provider_key_vars: settings.api_key_env.iter().cloned().collect(),
        ..Default::default()
    }
}

/// Where the options put ish's own files: its settings and sessions, its logs, and the database with the files
/// SQLite keeps beside it.
pub(crate) fn own_folders(options: &Options, settings: &RunSettings) -> Vec<PathBuf> {
    let mut own: Vec<PathBuf> = settings.config_dir.iter().cloned().collect();
    own.extend(settings.log_dir.iter().cloned());
    let database = options
        .db
        .as_deref()
        .map(ish_storage::wal::sqlite_database_file);
    if let Some(Ok(Some(file))) = database {
        own.extend(["", "-wal", "-shm", "-journal"].map(|end| {
            let mut name = file.clone().into_os_string();
            name.push(end);
            PathBuf::from(name)
        }));
    }
    own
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
    coding_options.container = crate::container::Container::of(options, &settings)?;
    let agent = create_coding_agent(model, &options.workspace, coding_options)?;
    if let Some(warning) = &agent.sandbox_warning {
        eprintln!("ish code: warning: {warning}");
    }
    if let Some(notice) = &agent.sandbox_notice {
        eprintln!("ish code: {notice}");
    }
    Ok((agent, settings))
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
    cancel: CancellationToken,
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
        .run_with_history_streaming_cancellable(
            trace_id(),
            Some(agent.system_prompt().to_string()),
            prompt,
            history,
            &mut on_event,
            cancel,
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

/// What Ctrl-C acts on in the interactive session: the running turn, if any (it is cancelled and
/// the session goes on), else the session itself (it ends with status 130).
#[derive(Clone, Default)]
pub(crate) struct Interrupts {
    state: Arc<Mutex<InterruptState>>,
    /// Raised when Ctrl-C ends the session.
    leave: CancellationToken,
}

/// What a Ctrl-C did.
#[derive(Debug, PartialEq)]
pub(crate) enum Pressed {
    /// The running turn is being cancelled.
    Cancelled,
    /// A cancelled turn is still winding down, or `/undo` is at work: nothing more to do.
    AlreadyHandled,
    /// The session is idle: it ends.
    Leave,
}

#[derive(Default)]
struct InterruptState {
    turn: Option<CancellationToken>,
    checkpoint: Option<crate::undo::Checkpoint>,
    /// Work a Ctrl-C does not stop half-way (`/undo`) is running.
    busy: bool,
    /// The latest `/undo` left something of its checkpoint to restore.
    incomplete: bool,
    /// Runs when a checkpoint has been taken, before the turn starts.
    #[cfg(test)]
    after_capture: Option<Box<dyn FnMut() + Send>>,
}

impl Interrupts {
    /// Handles one Ctrl-C: cancels the running turn, or ends the session when nothing runs.
    pub(crate) fn interrupt(&self) -> Pressed {
        let state = self.state.lock().unwrap();
        match &state.turn {
            Some(turn) if turn.is_cancelled() => Pressed::AlreadyHandled,
            Some(turn) => {
                turn.cancel();
                Pressed::Cancelled
            }
            None if state.busy => Pressed::AlreadyHandled,
            None => {
                self.leave.cancel();
                Pressed::Leave
            }
        }
    }

    /// See `InterruptState::after_capture`.
    #[cfg(test)]
    fn captured(&self) {
        let action = self.state.lock().unwrap().after_capture.take();
        if let Some(mut action) = action {
            action();
            self.state.lock().unwrap().after_capture = Some(action);
        }
    }

    fn set_busy(&self, busy: bool) {
        self.state.lock().unwrap().busy = busy;
    }

    /// Starts a turn: the token Ctrl-C cancels.
    fn begin_turn(&self) -> CancellationToken {
        let token = CancellationToken::new();
        self.state.lock().unwrap().turn = Some(token.clone());
        token
    }

    fn end_turn(&self) {
        self.state.lock().unwrap().turn = None;
    }

    /// The checkpoint of the latest prompt. It takes the place of the previous one under the
    /// same ref, so nothing of the previous one is left to delete.
    /// The line to print when the one replaced had an `/undo` that was not complete.
    fn set_checkpoint(&self, checkpoint: crate::undo::Checkpoint) -> Option<&'static str> {
        let mut state = self.state.lock().unwrap();
        state.checkpoint = Some(checkpoint);
        std::mem::take(&mut state.incomplete).then_some(
            "ish code: the /undo before was not complete; what it had left to restore is no longer kept",
        )
    }

    fn checkpoint(&self) -> Option<crate::undo::Checkpoint> {
        self.state.lock().unwrap().checkpoint.clone()
    }

    /// There is no checkpoint from now on: the one held, if any, is deleted.
    fn drop_checkpoint(&self) {
        let held = self.state.lock().unwrap().checkpoint.take();
        if let Some(held) = held {
            crate::undo::discard(&held);
        }
    }

    /// `/undo`: what to print, and whether the turn is undone (the conversation goes back too).
    /// A checkpoint that could not be restored completely is kept, so `/undo` can be run again.
    fn undo(&self) -> (String, bool) {
        let Some(checkpoint) = self.checkpoint() else {
            return ("Nothing to undo.".into(), false);
        };
        match crate::undo::restore(&checkpoint) {
            Err(error) => (
                format!("Undo failed, and nothing was changed: {error}\nRun /undo again once that is put right."),
                false,
            ),
            Ok(report) if report.complete() => {
                let mut state = self.state.lock().unwrap();
                state.checkpoint = None;
                state.incomplete = false;
                drop(state);
                let done = if report.restored.is_empty()
                    && report.removed.is_empty()
                    && !report.index_restored
                {
                    "There was nothing to undo in the files; the conversation is as it was before the most recent agent turn."
                } else {
                    "Restored the workspace state from before the most recent agent turn."
                };
                (format!("{}{done}", report.text()), true)
            }
            Ok(report) => {
                self.state.lock().unwrap().incomplete = true;
                (
                    format!(
                        "{}The undo is not complete. Run /undo again once the above is put right.",
                        report.text()
                    ),
                    false,
                )
            }
        }
    }
}

/// What a turn starts with, once `taken` came of preparing its checkpoint: what cannot be
/// taken is said, and the checkpoint before is given up when it would undo more than this turn.
fn after_prepare(
    interrupts: &Interrupts,
    cancel: &CancellationToken,
    warned: &mut std::collections::HashSet<String>,
    taken: Result<Option<crate::undo::Pending>, String>,
) -> Option<crate::undo::Pending> {
    match taken {
        Ok(Some(taken)) => {
            for line in unrecorded_warnings(warned, taken.unrecorded()) {
                eprintln!("{line}");
            }
            return Some(taken);
        }
        // What a cancelled prompt could not take says nothing about the repository.
        Ok(None) | Err(_) if cancel.is_cancelled() => {}
        Ok(None) => interrupts.drop_checkpoint(),
        // Something ended git, which says nothing about the repository either.
        Err(error) if crate::undo::ended_by_signal(&error) => eprintln!(
            "ish code: warning: no undo checkpoint for this turn: {error}; \
             /undo goes back to the one before"
        ),
        Err(error) => {
            interrupts.drop_checkpoint();
            eprintln!("ish code: warning: no undo checkpoint for this turn: {error}");
        }
    }
    None
}

/// The warnings for what a checkpoint could not record, without those already in `warned`.
fn unrecorded_warnings<'a>(
    warned: &mut std::collections::HashSet<String>,
    unrecorded: impl Iterator<Item = (String, &'a str)>,
) -> Vec<String> {
    unrecorded
        .filter(|(path, _)| warned.insert(path.clone()))
        .map(|(path, reason)| format!("ish code: warning: /undo will not restore {path}: {reason}"))
        .collect()
}

/// The line for a checkpoint that took long enough to be noticed.
fn slow_checkpoint(took: std::time::Duration) -> Option<String> {
    (took > std::time::Duration::from_secs(1)).then(|| {
        format!(
            "ish code: the undo checkpoint took {:.1} s",
            took.as_secs_f64()
        )
    })
}

/// What the session says when a turn failed: the error, and what became of the turn's work. The
/// conversation is the one from before the turn, so the model no longer knows what the turn
/// changed; the files stay changed, and `/undo` puts them back when there is a checkpoint.
fn failed_turn(error: &str, checkpoint: bool) -> String {
    let files = if checkpoint {
        "Files it changed stay changed; /undo puts them back."
    } else {
        "Files it changed stay changed."
    };
    format!(
        "ish code: the turn failed: {error}\nish code: the conversation is as it was before the turn. {files}"
    )
}

/// Watches Ctrl-C for the interactive session (see [`Interrupts`]).
fn spawn_interrupt_watcher(interrupts: Interrupts) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while tokio::signal::ctrl_c().await.is_ok() {
            match interrupts.interrupt() {
                Pressed::Cancelled => eprintln!("\nish code: turn cancelled"),
                Pressed::AlreadyHandled => {}
                Pressed::Leave => eprintln!(),
            }
        }
    })
}

/// `/compact`: keeps the leading system messages and the most recent turns, at most
/// [`COMPACT_KEEP`] messages after them when the turns allow it. The kept part starts at a user
/// message, so no tool result is kept without the assistant message that called it; the latest
/// turn is always kept whole.
fn compact(history: &mut Vec<ChatMessage>) {
    let system = history.iter().take_while(|m| m.role == "system").count();
    if history.len() - system <= COMPACT_KEEP {
        return;
    }
    let earliest = history.len() - COMPACT_KEEP;
    let start = (earliest..history.len())
        .find(|&i| history[i].role == "user")
        .or_else(|| {
            (system..earliest)
                .rev()
                .find(|&i| history[i].role == "user")
        });
    if let Some(start) = start {
        history.drain(system..start);
    }
}

const COMPACT_KEEP: usize = 12;

/// `history` up to its first assistant message with a tool call that has no result (a cancelled
/// turn ends there): a provider refuses a conversation with such a call. The message's text is
/// kept, its calls and whatever followed them are not.
fn without_unanswered_calls(mut history: Vec<ChatMessage>) -> Vec<ChatMessage> {
    let answered: std::collections::HashSet<&str> = history
        .iter()
        .filter(|m| m.role == "tool")
        .filter_map(|m| m.tool_call_id.as_deref())
        .collect();
    let unanswered = history.iter().position(|m| {
        m.tool_calls
            .iter()
            .flatten()
            .any(|call| !answered.contains(call.id.as_str()))
    });
    let Some(at) = unanswered else {
        return history;
    };
    history.truncate(at + 1);
    let mut message = history.pop().expect("the message found above");
    if !message.text().is_empty() {
        message.tool_calls = None;
        history.push(message);
    }
    history
}

async fn interactive(
    agent: &CodingAgent,
    workspace: &Path,
    model_name: &str,
    mode: &str,
    input: impl BufRead + Send + 'static,
) -> Result<bool, String> {
    let interrupts = Interrupts::default();
    let watcher = spawn_interrupt_watcher(interrupts.clone());
    let result = interactive_loop(agent, workspace, model_name, mode, input, &interrupts).await;
    watcher.abort();
    interrupts.drop_checkpoint();
    result
}

pub(crate) async fn interactive_loop(
    agent: &CodingAgent,
    workspace: &Path,
    model_name: &str,
    mode: &str,
    input: impl BufRead + Send + 'static,
    interrupts: &Interrupts,
) -> Result<bool, String> {
    println!("ish code · {} · /help for commands", workspace.display());
    let session = trace_id();
    let mut history = Vec::<ChatMessage>::new();
    let mut previous: Option<Vec<ChatMessage>> = None;
    // The paths already warned about: each is said once in a session.
    let mut warned = std::collections::HashSet::new();
    let mut lines = Lines::of(input);
    loop {
        // Waiting for a line ends on Ctrl-C too, so that the session closes as `/exit` closes it.
        let line = tokio::select! {
            biased;
            () = interrupts.leave.cancelled() => return Ok(true),
            line = lines.next() => line?,
        };
        let Some(line) = line else {
            break;
        };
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
                compact(&mut history);
                println!("Retained {} recent messages.", history.len());
            }
            "/undo" => {
                interrupts.set_busy(true);
                let (message, undone) = interrupts.undo();
                interrupts.set_busy(false);
                if undone {
                    if let Some(old) = previous.take() {
                        history = old;
                    }
                }
                println!("{message}");
            }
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
                // From here a Ctrl-C cancels this turn, also while the checkpoint is taken.
                let cancel = interrupts.begin_turn();
                // A read-only turn changes no file: no checkpoint then. The checkpoint before
                // stays the one `/undo` uses until this turn starts.
                let mut pending = None;
                if mode != "readonly" {
                    let began = std::time::Instant::now();
                    let taken = crate::undo::prepare(workspace, &session, &agent.created, &cancel);
                    if let Some(notice) = slow_checkpoint(began.elapsed()) {
                        eprintln!("{notice}");
                    }
                    pending = after_prepare(interrupts, &cancel, &mut warned, taken);
                }
                #[cfg(test)]
                interrupts.captured();
                if cancel.is_cancelled() {
                    interrupts.end_turn();
                    continue;
                }
                match pending.map(crate::undo::Pending::start).transpose() {
                    Ok(Some(checkpoint)) => {
                        if let Some(line) = interrupts.set_checkpoint(checkpoint) {
                            eprintln!("{line}");
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        interrupts.drop_checkpoint();
                        eprintln!("ish code: warning: no undo checkpoint for this turn: {error}");
                    }
                }
                let outcome = run_prompt(
                    agent,
                    prompt,
                    false,
                    Some(history.clone()),
                    true,
                    cancel.clone(),
                )
                .await;
                interrupts.end_turn();
                match outcome {
                    Ok(next) => {
                        previous = Some(std::mem::replace(
                            &mut history,
                            without_unanswered_calls(next),
                        ));
                    }
                    // The session goes on with the conversation as it was before the turn
                    // (and `/undo` still puts back the files the turn changed).
                    Err(error) => {
                        previous = Some(history.clone());
                        eprintln!("{}", failed_turn(&error, interrupts.checkpoint().is_some()));
                    }
                }
            }
        }
    }
    Ok(false)
}

/// The session's input, read on a thread of its own and only when asked: between prompts the
/// approval question reads the terminal itself.
struct Lines {
    ask: std::sync::mpsc::Sender<()>,
    read: tokio::sync::mpsc::Receiver<std::io::Result<Option<String>>>,
}

impl Lines {
    fn of(mut input: impl BufRead + Send + 'static) -> Self {
        let (ask, asked) = std::sync::mpsc::channel();
        let (send, read) = tokio::sync::mpsc::channel(1);
        std::thread::spawn(move || {
            while asked.recv().is_ok() {
                let mut line = String::new();
                let outcome = input
                    .read_line(&mut line)
                    .map(|length| (length > 0).then_some(line));
                if send.blocking_send(outcome).is_err() {
                    break;
                }
            }
        });
        Self { ask, read }
    }

    /// The next line; `None` at the end of the input.
    async fn next(&mut self) -> Result<Option<String>, String> {
        if self.ask.send(()).is_err() {
            return Ok(None);
        }
        match self.read.recv().await {
            Some(outcome) => outcome.map_err(|error| error.to_string()),
            None => Ok(None),
        }
    }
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
        let history =
            run_prompt(agent, prompt, true, None, false, CancellationToken::new()).await?;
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
    serve_mcp_on(agent, io::stdin().lock(), io::stdout().lock()).await
}

/// The JSON-RPC error response to the request `id`.
fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

/// [`serve_mcp`] reading requests from `input` and writing responses to `output`. A request that
/// cannot be served is answered with an error and the server keeps serving; a failed run is a
/// tool result with `isError`; a notification (no `id`) is never answered. Only a failure to read
/// the input or write a response ends it.
async fn serve_mcp_on(
    agent: &CodingAgent,
    input: impl BufRead,
    mut output: impl Write,
) -> Result<(), String> {
    for line in input.lines() {
        let line = line.map_err(|e| e.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                write_rpc(
                    &mut output,
                    &rpc_error(&Value::Null, -32700, &e.to_string()),
                )?;
                continue;
            }
        };
        let Some(id) = req.get("id").filter(|id| !id.is_null()).cloned() else {
            // A notification (`notifications/initialized`, `notifications/cancelled`, ...).
            continue;
        };
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
        let response = match method {
            "initialize" => Ok(
                json!({"protocolVersion":ish_caps::mcp::MCP_LEGACY_VERSION,"capabilities":{"tools":{}},"serverInfo":{"name":"ish-code","version":env!("CARGO_PKG_VERSION")}}),
            ),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(
                json!({"tools":[{"name":"run","description":"Run a coding task in the configured workspace.","inputSchema":{"type":"object","properties":{"prompt":{"type":"string"}},"required":["prompt"]}}]}),
            ),
            "tools/call" => match (
                params.get("name").and_then(Value::as_str),
                params.pointer("/arguments/prompt").and_then(Value::as_str),
            ) {
                (Some("run"), Some(prompt)) => Ok(match agent.run(prompt).await {
                    Ok(r) => json!({"content":[{"type":"text","text":r.content}],"isError":false}),
                    Err(error) => json!({"content":[{"type":"text","text":error}],"isError":true}),
                }),
                (Some("run"), None) => Err((
                    -32602,
                    "tools/call of run requires arguments.prompt (a string)".to_string(),
                )),
                (Some(other), _) => Err((-32602, format!("unknown tool: {other}"))),
                (None, _) => Err((-32602, "tools/call requires params.name".to_string())),
            },
            _ => Err((-32601, "Method not found".to_string())),
        };
        let reply = match response {
            Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
            Err((code, message)) => rpc_error(&id, code, &message),
        };
        write_rpc(&mut output, &reply)?;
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
    let calls = !matches!(
        options.command.as_str(),
        "help" | "version" | "settings" | "login" | "logout" | "status"
    );
    if calls && !options.login {
        if let Some(warning) =
            ish_models::transport::root_certificates_warning(&|name| std::env::var_os(name))
        {
            eprintln!("ish code: warning: {warning}");
        }
    }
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
        "login" | "logout" | "status" => return crate::login::run(&options),
        "serve-acp" if options.login => return crate::login::run(&options),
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
    input: impl BufRead + Send + 'static,
    env: &(dyn Fn(&str) -> Option<String> + Sync),
) -> i32 {
    let result = async {
        let (agent, settings) = make_agent(&options, model, env)?;
        let model_name = settings.model.clone();
        agent
            .start_container()
            .await
            .map_err(|error| format!("{}: {error}", ish_caps::backend::SANDBOX_UNAVAILABLE))?;
        let result = match options.command.as_str() {
            "eval" => eval_jsonl(
                &agent,
                options
                    .prompt
                    .as_deref()
                    .ok_or("eval requires a JSONL path")?,
            )
            .await
            .map(|()| 0),
            "code" => interactive(
                &agent,
                &options.workspace,
                &model_name,
                &options.mode,
                input,
            )
            .await
            .map(|interrupted| {
                if interrupted {
                    headless::EXIT_INTERRUPTED
                } else {
                    0
                }
            }),
            "serve-mcp" => serve_mcp(&agent).await.map(|()| 0),
            other => Err(format!("unknown command: {other}")),
        };
        for warning in agent.close().await {
            eprintln!("ish code: warning: {warning}");
        }
        result
    }
    .await;
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("ish code: {e}");
            1
        }
    }
}

pub const HELP: &str = "ish code [code] | run <prompt> | run --task-file <path|-> | settings | eval <jsonl> | serve-acp | serve-mcp
                 login | logout | status

Sign-in: `ish code login` asks for the provider and its key and stores it (macOS Keychain, Windows Credential Manager,
  elsewhere a file only you can read) for the provider's address; `logout` removes it; `status` says where the key comes
  from. A variable wins over a stored key. ISH_CREDENTIAL_STORE=file keeps keys in the file on every system.
  `serve-acp ... --login` is the same login, as ACP clients start it.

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
  --models ID[,ID]              ISH_MODELS (more models a session can be switched to; repeatable)
  --context-window N            ISH_CONTEXT_WINDOW
  --max-output-tokens N         ISH_MAX_OUTPUT_TOKENS
  --images on|off               ISH_IMAGES
  --config-dir PATH             ISH_CONFIG_DIR (default: a fresh folder)
  --trajectory PATH             ISH_TRAJECTORY (default: none; /logs/agent/trajectory.json when isolated)
  --log-dir PATH                ISH_LOG_DIR (default: none; /logs/agent when isolated)
  --isolated[=force]            the run is inside a container (checked), or force for a VM
  --sandbox MODE                ISH_SANDBOX: workspace (commands write only there, no network), workspace_network,
                                container, container_network (commands and file tools run in a container of docker or
                                podman that has the project folder), off (default: workspace; off for run and eval)
  --sandbox-image IMAGE         ISH_SANDBOX_IMAGE: what the container is made of (default: buildpack-deps:bookworm, about
                                1 GB to download once)
Other: --workspace, -w PATH; --mode auto|ask|readonly; --output-format text|json; --max-turns N (default: none);
  --planner, --subagents, --skills, --context-tools (off by default); --db PATH; --format json (settings);
  --version, -V; --help, -h
Exit status: 0 finished (any stop reason), 1 the run failed for another reason (a tool, the --db store), 2 bad configuration
  or usage, 3 provider failure, 4 context overflow, 130 interrupted (a second signal ends ish at once).";

#[cfg(test)]
mod tests {
    use super::*;

    /// The `--flag` words of `text`.
    fn flags_in(text: &str) -> std::collections::BTreeSet<String> {
        let mut flags = std::collections::BTreeSet::new();
        let mut rest = text;
        while let Some(at) = rest.find("--") {
            let word: String = rest[at..]
                .chars()
                .take_while(|c| *c == '-' || c.is_ascii_lowercase())
                .collect();
            rest = &rest[at + word.len()..];
            if word.len() > 2 {
                flags.insert(word);
            }
        }
        flags
    }

    #[test]
    fn the_help_lists_exactly_the_flags_the_parser_accepts() {
        // The parser's flags are the patterns of its one `match flag`: read them from the source,
        // so a flag added or removed there without the help changes this test's result.
        let parse = |args: &[&str]| parse_options_from(args.iter().map(|a| a.to_string()));
        let source = include_str!("cli.rs");
        let start = source.find("        match flag {").unwrap();
        let end = start + source[start..].find("            operand if").unwrap();
        let accepted: std::collections::BTreeSet<String> = source[start..end]
            .lines()
            .filter_map(|line| line.trim_start().strip_prefix('"'))
            .filter_map(|line| line.split('"').next())
            .filter(|flag| flag.starts_with("--"))
            .map(str::to_string)
            .collect();
        assert!(accepted.len() > 20, "{accepted:?}");
        assert_eq!(flags_in(HELP), accepted);
        // Each one is a flag in fact, and what the help does not list is refused.
        for flag in &accepted {
            let error = parse(&["run", "p", flag]).err().unwrap_or_default();
            assert!(!error.starts_with("unknown argument"), "{flag}: {error}");
        }
        for flag in [
            "--no-subagents",
            "--no-planner",
            "--no-skills",
            "--no-context-tools",
        ] {
            assert_eq!(
                parse(&["run", "p", flag]).err(),
                Some(format!("unknown argument: {flag}"))
            );
        }
    }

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

    #[test]
    fn the_run_prompt_may_stand_among_the_options_and_must_not_be_empty() {
        let parse = |args: &[&str]| parse_options_from(args.iter().map(|a| a.to_string()));
        let options = parse(&["run", "--model", "m", "the task", "--max-turns", "3"]).unwrap();
        assert_eq!(options.prompt.as_deref(), Some("the task"));
        assert_eq!(options.flags.model.as_deref(), Some("m"));
        assert!(parse(&["run", "one", "two"])
            .unwrap_err()
            .contains("unexpected argument: two"));
        assert!(parse(&["run", ""])
            .unwrap_err()
            .contains("must not be empty"));
        assert!(parse(&["run", "  "])
            .unwrap_err()
            .contains("must not be empty"));
        // An unknown command is refused while parsing, before any key or model is looked at.
        assert!(parse(&["frobnicate"])
            .unwrap_err()
            .contains("unknown command: frobnicate"));
        // There are no `--no-*` spellings: every toggle is off unless named.
        assert!(parse(&["run", "t", "--no-subagents"]).is_err());
    }

    fn message(role: &str) -> ChatMessage {
        let mut m = ChatMessage::user("x");
        m.role = role.into();
        m
    }

    #[test]
    fn compact_keeps_whole_turns_from_a_user_message() {
        let mut history = vec![message("system")];
        for _ in 0..5 {
            // user, assistant calling two tools, their results, the answer: a cut by position
            // would land inside a turn
            history.extend(["user", "assistant", "tool", "tool", "assistant"].map(message));
        }
        compact(&mut history);
        let roles: Vec<&str> = history.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles[0], "system");
        assert_eq!(roles[1], "user", "{roles:?}");
        assert!(history.len() - 1 <= COMPACT_KEEP, "{roles:?}");
        // A last turn longer than the limit is kept whole.
        let mut long = vec![message("user")];
        long.extend((0..20).flat_map(|_| ["assistant", "tool"].map(message)));
        let before = long.len();
        compact(&mut long);
        assert_eq!(long.len(), before);
    }

    #[test]
    fn ctrl_c_cancels_the_running_turn_and_between_turns_ends_the_session() {
        let interrupts = Interrupts::default();
        let turn = interrupts.begin_turn();
        assert_eq!(interrupts.interrupt(), Pressed::Cancelled);
        assert!(turn.is_cancelled());
        // A second one while the cancelled turn winds down, or during `/undo`, ends nothing.
        assert_eq!(interrupts.interrupt(), Pressed::AlreadyHandled);
        interrupts.end_turn();
        interrupts.set_busy(true);
        assert_eq!(interrupts.interrupt(), Pressed::AlreadyHandled);
        interrupts.set_busy(false);
        assert!(!interrupts.leave.is_cancelled());
        assert_eq!(interrupts.interrupt(), Pressed::Leave);
        assert!(interrupts.leave.is_cancelled());
    }

    /// Input that gives nothing until the test lets go of it, as a terminal does.
    struct Silent(std::sync::mpsc::Receiver<()>);

    impl io::Read for Silent {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            let _ = self.0.recv();
            Ok(0)
        }
    }

    /// Ctrl-C at the prompt returns from the session, so that what `/exit` cleans up is cleaned.
    #[tokio::test(flavor = "multi_thread")]
    async fn ctrl_c_at_the_prompt_returns_from_the_session() {
        let folder = Folder(std::env::temp_dir().join(format!("ish-code-leave-{}", trace_id())));
        std::fs::create_dir_all(&folder.0).unwrap();
        let model: Arc<dyn ish_models::ModelBackend> =
            Arc::new(ish_models::MockModel::new(Vec::new()));
        let agent = create_coding_agent(model, &folder.0, CodingAgentOptions::default()).unwrap();
        let interrupts = Interrupts::default();
        let (hold, held) = std::sync::mpsc::channel();
        let pressed = {
            let interrupts = interrupts.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(200));
                interrupts.interrupt()
            })
        };
        let left = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            interactive_loop(
                &agent,
                &folder.0,
                "m",
                "readonly",
                io::BufReader::new(Silent(held)),
                &interrupts,
            ),
        )
        .await
        .expect("the session returned while its input was silent")
        .unwrap();
        drop(hold);
        assert!(left);
        assert_eq!(pressed.join().unwrap(), Pressed::Leave);
    }

    /// A model whose first reply calls `bash` with a command that never ends; every later call
    /// records the conversation it was given and answers "ok".
    struct Busy {
        command: String,
        seen: Mutex<Vec<Vec<ChatMessage>>>,
    }

    #[async_trait::async_trait]
    impl ish_models::ModelBackend for Busy {
        async fn generate(
            &self,
            history: &[ChatMessage],
        ) -> Result<ish_data_plane::types::ModelResponse, String> {
            let mut reply = ish_models::MockModel::new(Vec::new()).generate(&[]).await?;
            let first = {
                let mut seen = self.seen.lock().unwrap();
                seen.push(history.to_vec());
                seen.len() == 1
            };
            if first {
                reply.content = None;
                reply.tool_calls = vec![ish_data_plane::types::ToolCall {
                    id: "call-1".into(),
                    name: "bash".into(),
                    arguments: json!({"command": self.command}),
                }];
            } else {
                reply.content = Some("ok".into());
            }
            Ok(reply)
        }
    }

    /// Waits (at most a minute) until `done` holds, checking every 50 ms.
    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "timed out: {what}");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    // NOT RUN ON THIS BRANCH: it needs the core to stop the command of a cancelled `bash` call,
    // which the base of this branch does not do (the command runs on until its timeout). The
    // session no longer stops it itself. Remove this attribute when the core change is merged:
    // the test must pass unchanged.
    async fn ctrl_c_ends_the_running_command_and_the_session_takes_the_next_prompt() {
        let folder = Folder(std::env::temp_dir().join(format!("ish-code-ctrl-c-{}", trace_id())));
        std::fs::create_dir_all(&folder.0).unwrap();
        // The command appends a line every tenth of a second for as long as it lives.
        let model = Arc::new(Busy {
            command: "while :; do echo tick >> ticks; sleep 0.1; done".into(),
            seen: Mutex::new(Vec::new()),
        });
        let agent =
            create_coding_agent(model.clone(), &folder.0, CodingAgentOptions::default()).unwrap();
        let ticks = folder.0.join("ticks");
        let interrupts = Interrupts::default();
        // The user presses Ctrl-C once the command is running.
        let pressed = {
            let (interrupts, ticks) = (interrupts.clone(), ticks.clone());
            std::thread::spawn(move || {
                wait_until("the command started", || ticks.exists());
                interrupts.interrupt()
            })
        };
        let workspace = folder.0.clone();
        let input = io::Cursor::new(b"first\nsecond\n".to_vec());
        interactive_loop(&agent, &workspace, "m", "readonly", input, &interrupts)
            .await
            .unwrap();
        // It cancelled the turn; it did not end the session.
        assert_eq!(pressed.join().unwrap(), Pressed::Cancelled);
        // The session took the next prompt, with a conversation a provider accepts: every tool
        // call the cancelled turn kept has its result.
        let seen = model.seen.lock().unwrap().clone();
        let last = seen.last().unwrap();
        assert!(seen.len() >= 2, "{}", seen.len());
        assert_eq!(last.last().unwrap().text(), "second");
        let results: Vec<&str> = last
            .iter()
            .filter_map(|m| m.tool_call_id.as_deref())
            .collect();
        for call in last.iter().filter_map(|m| m.tool_calls.as_ref()).flatten() {
            assert!(
                results.contains(&call.id.as_str()),
                "{} has no result",
                call.id
            );
        }
        // The command's processes are gone: its file stops growing.
        let size = || std::fs::metadata(&ticks).map(|m| m.len()).unwrap_or(0);
        let mut before = size();
        wait_until("the command ended", || {
            std::thread::sleep(std::time::Duration::from_millis(500));
            let now = size();
            let stopped = now == before;
            before = now;
            stopped
        });
    }

    /// A model that fails its first `failures` calls, then answers "ok".
    struct Flaky {
        failures: std::sync::atomic::AtomicUsize,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ish_models::ModelBackend for Flaky {
        async fn generate(
            &self,
            _history: &[ChatMessage],
        ) -> Result<ish_data_plane::types::ModelResponse, String> {
            use std::sync::atomic::Ordering;
            self.calls.fetch_add(1, Ordering::SeqCst);
            let left = self.failures.load(Ordering::SeqCst);
            if left > 0 {
                self.failures.store(left - 1, Ordering::SeqCst);
                return Err("Model API error (400): the request was refused".into());
            }
            let mut reply = ish_models::MockModel::new(Vec::new()).generate(&[]).await?;
            reply.content = Some("ok".into());
            Ok(reply)
        }
    }

    fn flaky(failures: usize) -> Arc<Flaky> {
        Arc::new(Flaky {
            failures: failures.into(),
            calls: 0.into(),
        })
    }

    struct Folder(PathBuf);
    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn agent_in(name: &str, model: Arc<Flaky>) -> (CodingAgent, Folder) {
        let folder = Folder(std::env::temp_dir().join(format!("ish-code-{name}-{}", trace_id())));
        std::fs::create_dir_all(&folder.0).unwrap();
        let agent = create_coding_agent(model, &folder.0, CodingAgentOptions::default()).unwrap();
        (agent, folder)
    }

    #[tokio::test]
    async fn a_failed_turn_keeps_the_session_and_its_history() {
        let model = flaky(1);
        let (agent, folder) = agent_in("failed-turn", model.clone());
        let input = io::Cursor::new(b"first\nsecond\n/exit\n".to_vec());
        let interrupts = Interrupts::default();
        let workspace = folder.0.clone();
        interactive_loop(&agent, &workspace, "m", "auto", input, &interrupts)
            .await
            .unwrap();
        assert_eq!(model.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn serve_mcp_answers_errors_keeps_serving_and_never_answers_notifications() {
        let model = flaky(1);
        let (agent, _folder) = agent_in("serve-mcp", model);
        let requests = [
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run","arguments":{}}}),
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"other","arguments":{"prompt":"x"}}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"run","arguments":{"prompt":"x"}}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"run","arguments":{"prompt":"y"}}}),
            json!({"jsonrpc":"2.0","id":5,"method":"nope"}),
            json!({"jsonrpc":"2.0","method":"nope/notification"}),
            json!({"jsonrpc":"2.0","id":6,"method":"ping"}),
        ];
        let input: String = requests.iter().map(|r| format!("{r}\n")).collect();
        let mut output = Vec::new();
        serve_mcp_on(&agent, io::Cursor::new(input.into_bytes()), &mut output)
            .await
            .unwrap();
        let replies: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let ids: Vec<Value> = replies.iter().map(|r| r["id"].clone()).collect();
        assert_eq!(
            ids,
            vec![json!(1), json!(2), json!(3), json!(4), json!(5), json!(6)]
        );
        assert_eq!(replies[0]["error"]["code"], -32602);
        assert_eq!(replies[1]["error"]["code"], -32602);
        assert_eq!(replies[2]["result"]["isError"], true);
        assert_eq!(replies[3]["result"]["isError"], false);
        assert_eq!(replies[3]["result"]["content"][0]["text"], "ok");
        assert_eq!(replies[4]["error"]["code"], -32601);
        assert_eq!(replies[5]["result"], json!({}));
    }

    /// What a scripted model call does before it answers: `Some` is the tool call it makes,
    /// `None` the answer "ok".
    type Step = Box<dyn FnOnce() -> Option<(&'static str, Value)> + Send>;

    /// A model that runs one step per call, then answers "ok".
    struct Scripted(Mutex<std::collections::VecDeque<Step>>);

    #[async_trait::async_trait]
    impl ish_models::ModelBackend for Scripted {
        async fn generate(
            &self,
            _history: &[ChatMessage],
        ) -> Result<ish_data_plane::types::ModelResponse, String> {
            let mut reply = ish_models::MockModel::new(Vec::new()).generate(&[]).await?;
            let step = self.0.lock().unwrap().pop_front();
            match step.and_then(|step| step()) {
                Some((name, arguments)) => {
                    reply.content = None;
                    reply.tool_calls = vec![ish_data_plane::types::ToolCall {
                        id: "call-1".into(),
                        name: name.into(),
                        arguments,
                    }];
                }
                None => reply.content = Some("ok".into()),
            }
            Ok(reply)
        }
    }

    /// From the second prompt on the checkpoint keeps its ref (so a `git gc` during the turn
    /// prunes nothing of it), and `/undo` restores it: the file a command changed goes back,
    /// and the file and folder a `write` call created are removed.
    #[tokio::test]
    async fn the_checkpoint_of_a_second_prompt_keeps_its_ref_and_undo_restores_it() {
        use crate::undo::tests::{repo, run, state};
        let repo = repo();
        let root = repo.0.clone();
        let before = state(&root);
        let refs = Arc::new(Mutex::new(String::new()));
        let steps: Vec<Step> = vec![
            // The first prompt.
            Box::new(|| None),
            // The second prompt: a `write` call, then a change made as a command makes it.
            Box::new({
                let (root, refs) = (root.clone(), refs.clone());
                move || {
                    *refs.lock().unwrap() =
                        run(&root, &["for-each-ref", "--format=%(refname)", "refs/ish/"]);
                    run(&root, &["gc", "-q", "--prune=now"]);
                    Some((
                        "write",
                        json!({"path": "new/made.txt", "content": "agent\n"}),
                    ))
                }
            }),
            Box::new({
                let root = root.clone();
                move || {
                    assert!(root.join("new/made.txt").exists());
                    std::fs::write(root.join("unstaged.txt"), "agent\n").unwrap();
                    None
                }
            }),
        ];
        let model = Arc::new(Scripted(Mutex::new(steps.into())));
        let agent = create_coding_agent(model, &root, CodingAgentOptions::default()).unwrap();
        let interrupts = Interrupts::default();
        let input = io::Cursor::new(b"first\nsecond\n/undo\n".to_vec());
        interactive_loop(&agent, &root, "m", "auto", input, &interrupts)
            .await
            .unwrap();
        let refs = refs.lock().unwrap().clone();
        assert!(refs.starts_with("refs/ish/undo/ish-code-"), "{refs:?}");
        assert_eq!(refs.lines().count(), 1, "{refs:?}");
        assert_eq!(state(&root), before);
        assert!(!root.join("new").exists());
        // The undo used the checkpoint up.
        assert!(interrupts.checkpoint().is_none());
        assert!(run(&root, &["for-each-ref", "refs/ish/"]).is_empty());
    }

    /// Records the conversation of each call of a [`Scripted`] model.
    struct Heard {
        model: Scripted,
        seen: Arc<Mutex<Vec<Vec<String>>>>,
    }

    #[async_trait::async_trait]
    impl ish_models::ModelBackend for Heard {
        async fn generate(
            &self,
            history: &[ChatMessage],
        ) -> Result<ish_data_plane::types::ModelResponse, String> {
            self.seen
                .lock()
                .unwrap()
                .push(history.iter().map(ChatMessage::text).collect());
            self.model.generate(history).await
        }
    }

    /// A prompt cancelled while its checkpoint is taken leaves the turn before undoable, in the
    /// files and in the conversation alike.
    #[tokio::test(flavor = "multi_thread")]
    async fn undo_after_a_prompt_cancelled_before_it_ran_undoes_the_turn_before() {
        use crate::undo::tests::{repo, state};
        let repo = repo();
        let root = repo.0.clone();
        let before = state(&root);
        let steps: Vec<Step> = vec![Box::new(|| {
            Some((
                "write",
                json!({"path": "unstaged.txt", "content": "agent\n"}),
            ))
        })];
        let seen = Arc::new(Mutex::new(Vec::new()));
        let model = Arc::new(Heard {
            model: Scripted(Mutex::new(steps.into())),
            seen: seen.clone(),
        });
        let agent = create_coding_agent(model, &root, CodingAgentOptions::default()).unwrap();
        let interrupts = Interrupts::default();
        let mut taken = 0;
        interrupts.state.lock().unwrap().after_capture = Some(Box::new({
            let interrupts = interrupts.clone();
            move || {
                taken += 1;
                // The second prompt is cancelled before its turn starts.
                if taken == 2 {
                    assert_eq!(interrupts.interrupt(), Pressed::Cancelled);
                }
            }
        }));
        let input = io::Cursor::new(b"first\nsecond\n/undo\nthird\n".to_vec());
        interactive_loop(&agent, &root, "m", "auto", input, &interrupts)
            .await
            .unwrap();
        assert_eq!(state(&root), before);
        let last = seen.lock().unwrap().last().unwrap().clone();
        assert!(last.iter().any(|text| text == "third"), "{last:?}");
        assert!(
            !last.iter().any(|text| text == "first" || text == "second"),
            "{last:?}"
        );
    }

    #[test]
    fn an_undo_that_changes_nothing_does_not_claim_a_restore() {
        use crate::undo::tests::repo;
        let repo = repo();
        let interrupts = Interrupts::default();
        let recorder = crate::undo::Recorder::default();
        interrupts.set_checkpoint(
            crate::undo::capture(&repo.0, "nothing", &recorder)
                .unwrap()
                .unwrap(),
        );
        let (message, undone) = interrupts.undo();
        assert!(undone, "{message}");
        assert!(message.contains("nothing to undo"), "{message}");
        assert!(!message.contains("Restored"), "{message}");
    }

    /// A Ctrl-C that reaches git before the token is cancelled costs no checkpoint.
    #[test]
    fn a_git_command_ended_by_a_signal_keeps_the_checkpoint() {
        let repo = crate::undo::tests::repo();
        let recorder = crate::undo::Recorder::default();
        let interrupts = Interrupts::default();
        let held = crate::undo::capture(&repo.0, "signalled", &recorder)
            .unwrap()
            .unwrap();
        interrupts.set_checkpoint(held);
        let taken = |error: &str| {
            after_prepare(
                &interrupts,
                &CancellationToken::new(),
                &mut std::collections::HashSet::new(),
                Err(error.to_string()),
            );
            interrupts.checkpoint().is_some()
        };
        assert!(taken("git add was ended by a signal"));
        assert!(!taken("git add failed: broken"));
    }

    #[test]
    fn a_path_the_checkpoint_cannot_record_is_warned_about_once() {
        let mut warned = std::collections::HashSet::new();
        let mut said = |paths: &[&str]| {
            unrecorded_warnings(
                &mut warned,
                paths.iter().map(|path| (path.to_string(), "too large")),
            )
        };
        assert_eq!(
            said(&["a"]),
            ["ish code: warning: /undo will not restore a: too large"]
        );
        assert_eq!(said(&["a", "b"]).len(), 1);
        assert!(said(&["a", "b"]).is_empty());
    }

    /// A prompt after an `/undo` that was not complete gives up what was left to restore.
    #[test]
    fn replacing_a_checkpoint_whose_undo_was_not_complete_is_said() {
        use crate::undo::tests::repo;
        let repo = repo();
        let recorder = crate::undo::Recorder::default();
        let next = || {
            crate::undo::capture(&repo.0, "replaced", &recorder)
                .unwrap()
                .unwrap()
        };
        let interrupts = Interrupts::default();
        assert_eq!(interrupts.set_checkpoint(next()), None);
        interrupts.state.lock().unwrap().incomplete = true;
        let line = interrupts.set_checkpoint(next()).expect("a line");
        assert!(line.contains("not complete"), "{line}");
        assert_eq!(interrupts.set_checkpoint(next()), None);
    }

    #[test]
    fn a_checkpoint_that_takes_over_a_second_is_said() {
        let second = std::time::Duration::from_secs(1);
        assert_eq!(slow_checkpoint(second), None);
        assert_eq!(
            slow_checkpoint(second * 5 / 2).unwrap(),
            "ish code: the undo checkpoint took 2.5 s"
        );
    }

    #[test]
    fn a_failed_turn_says_what_became_of_its_work() {
        let with = failed_turn("the provider refused", true);
        assert_eq!(
            with,
            "ish code: the turn failed: the provider refused\nish code: the conversation is as it was before the turn. Files it changed stay changed; /undo puts them back."
        );
        let without = failed_turn("the provider refused", false);
        assert!(
            without.ends_with("Files it changed stay changed."),
            "{without}"
        );
    }

    #[test]
    fn an_undo_that_is_not_complete_keeps_its_checkpoint_for_the_next_undo() {
        use crate::undo::tests::{repo, state};
        let repo = repo();
        let root = &repo.0;
        let before = state(root);
        let interrupts = Interrupts::default();
        assert_eq!(interrupts.undo(), ("Nothing to undo.".to_string(), false));
        let recorder = crate::undo::Recorder::default();
        interrupts.set_checkpoint(
            crate::undo::capture(root, "retry", &recorder)
                .unwrap()
                .unwrap(),
        );
        // The turn edits one file and puts a folder where another was.
        std::fs::write(root.join("unstaged.txt"), "agent\n").unwrap();
        std::fs::remove_file(root.join("partly.txt")).unwrap();
        std::fs::create_dir(root.join("partly.txt")).unwrap();
        let (message, undone) = interrupts.undo();
        assert!(!undone, "{message}");
        assert!(message.contains("Restored 1: unstaged.txt"), "{message}");
        assert!(
            message.contains("Could not be restored:\n  partly.txt: a folder now stands"),
            "{message}"
        );
        assert!(message.ends_with("Run /undo again once the above is put right."));
        assert!(interrupts.state.lock().unwrap().incomplete);
        // The folder is moved away, and the same `/undo` finishes.
        std::fs::remove_dir(root.join("partly.txt")).unwrap();
        let (message, undone) = interrupts.undo();
        assert!(undone, "{message}");
        assert!(message.contains("Restored 1: partly.txt"), "{message}");
        assert_eq!(state(root), before);
        assert_eq!(interrupts.undo(), ("Nothing to undo.".to_string(), false));
    }

    #[tokio::test]
    async fn a_prompt_leaves_the_users_repository_as_it_was_and_readonly_takes_no_checkpoint() {
        use crate::undo::tests::{repo, run, state, untouched};
        for mode in ["auto", "readonly"] {
            let repo = repo();
            let before = state(&repo.0);
            let kept = untouched(&repo.0);
            let agent =
                create_coding_agent(flaky(0), &repo.0, CodingAgentOptions::default()).unwrap();
            let interrupts = Interrupts::default();
            interactive_loop(
                &agent,
                &repo.0,
                "m",
                mode,
                io::Cursor::new(b"hello\n".to_vec()),
                &interrupts,
            )
            .await
            .unwrap();
            // Modification times and the index file, then status, stash list and the diffs.
            assert_eq!(untouched(&repo.0), kept, "{mode}");
            assert_eq!(state(&repo.0), before, "{mode}");
            let refs = run(&repo.0, &["for-each-ref", "refs/ish/"]);
            assert_eq!(refs.is_empty(), mode == "readonly", "{mode}: {refs}");
            // The session's end removes its checkpoint.
            interrupts.drop_checkpoint();
            assert!(run(&repo.0, &["for-each-ref", "refs/ish/"]).is_empty());
        }
    }
}
