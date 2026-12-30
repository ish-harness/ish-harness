//! `ish code`: argument parsing and the subcommands (`run`, `settings`, `eval`, `serve-acp`, `serve-mcp`, interactive).

use crate::agent::{create_coding_agent, visible, CodingAgent, CodingAgentOptions};
use crate::config::{IsolatedFlag, RawFlags, RunSettings};
use crate::headless;
use ish_caps::confine::SandboxMode;
use ish_data_plane::types::StopReason;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{self, BufRead, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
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
    /// The session the terminal goes on with (`--resume`).
    pub resume: Option<String>,
    /// `trust --remove`: take the answers about the folder back.
    pub remove: bool,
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
    let mut folder_named = false;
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
        resume: None,
        remove: false,
    };
    while let Some(arg) = args.next() {
        // What follows `--` is the operand, also when it begins with `-`.
        if arg == "--" && takes_operand {
            for operand in args.by_ref() {
                if task_file {
                    return Err("provide either a run prompt or --task-file, not both".into());
                }
                if prompt.is_some() {
                    return Err(format!("unexpected argument: {operand}"));
                }
                prompt = Some(operand);
            }
            break;
        }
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
            // Only a session has a plan to decide on.
            "--mode" => {
                let session = ["code", "serve-acp"].contains(&&*out.command);
                out.mode = match value("--mode")? {
                    mode if session && mode == "plan" => mode,
                    mode => crate::agent::permission_mode(&mode)
                        .map_err(|_| crate::agent::unsupported_mode(&mode, session))?
                        .to_string(),
                };
                out.mode_given = true;
            }
            "--resume" => out.resume = Some(value("--resume")?),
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
            "--remove" => out.remove = true,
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
            folder if out.command == "trust" && !folder.starts_with('-') && inline.is_none() => {
                if std::mem::replace(&mut folder_named, true) {
                    return Err(format!("unexpected argument: {folder}"));
                }
                out.workspace = PathBuf::from(folder);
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
    if out.remove && out.command != "trust" {
        return Err("--remove is only supported by trust".into());
    }
    if out.resume.is_some() && out.command != "code" {
        return Err("--resume is only supported by the interactive session".into());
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
    "trust",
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

/// With `--db` the stored full tool outputs (and background-job logs) are kept beside the
/// database, in `<database file>.tool-output`, so the paths its tool results name ("full
/// output: PATH") still exist after ish exits, and the next start with the same database uses
/// the same folder. They stay owner-only, like the database file. Without `--db` (or with an
/// in-memory store) there is no such folder. One that cannot be used (it cannot be created, or it
/// is a link, not a folder, or another user's) is skipped with a warning, as in a headless run.
pub(crate) fn kept_outputs(options: &Options) -> Option<PathBuf> {
    options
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
        })
}

fn make_agent(
    options: &Options,
    model: Option<Arc<dyn ish_models::ModelBackend>>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<CodingAgent, String> {
    let settings = RunSettings::resolve(&options.flags, env, std::path::Path::new("/"), true)?;
    let model = model.unwrap_or_else(|| crate::model::build_model(&settings));
    let mut coding_options = agent_options(options, &settings);
    coding_options.output_dir = kept_outputs(options);
    coding_options.container = crate::container::Container::of(options, &settings)?;
    let agent = create_coding_agent(model, &options.workspace, coding_options)?;
    if let Some(warning) = &agent.sandbox_warning {
        eprintln!("ish code: warning: {warning}");
    }
    if let Some(notice) = &agent.sandbox_notice {
        eprintln!("ish code: {notice}");
    }
    Ok(agent)
}

pub(crate) fn trace_id() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("ish-code-{}-{now}", std::process::id())
}

/// Why `ish code` ends with an error, and the status it exits with: the same as `run`'s.
#[derive(Debug)]
pub(crate) struct Failed {
    pub(crate) exit: i32,
    pub(crate) message: String,
}

impl Failed {
    /// The configuration or the usage is at fault.
    pub(crate) fn config(message: impl Into<String>) -> Self {
        let exit = headless::EXIT_CONFIG;
        let message = message.into();
        Failed { exit, message }
    }

    /// Anything that is neither the provider's nor the configuration's.
    pub(crate) fn other(message: impl Into<String>) -> Self {
        let exit = headless::EXIT_RUN_FAILED;
        let message = message.into();
        Failed { exit, message }
    }
}

/// Runs one prompt on its own and prints the result.
async fn run_prompt(agent: &CodingAgent, prompt: &str) -> Result<(), Failed> {
    let mut on_event = |event: ish_data_plane::types::StreamEvent| {
        if let Some(note) = retry_note(&event.event_type, &event.data) {
            eprintln!("{note}");
        }
    };
    let result = agent
        .runner()
        .run_with_history_events_typed(
            trace_id(),
            Some(agent.system_prompt().to_string()),
            prompt.to_string(),
            None,
            None,
            Some(&mut on_event),
            Some(CancellationToken::new()),
            None,
            None,
        )
        .await
        .map_err(|error| Failed {
            exit: headless::exit_status_of(&error),
            message: error.to_string(),
        })?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).map_err(|e| Failed::other(e.to_string()))?
    );
    Ok(())
}

/// What an event says when a model call waits before it is tried again.
pub(crate) fn retry_note(kind: &str, data: &Value) -> Option<String> {
    let wait = data["delay_ms"].as_u64();
    let wait = wait.filter(|ms| *ms > 0 && kind == "stream_retry")?;
    let reason = visible(data["reason"].as_str().unwrap_or("the model call failed"));
    let seconds = wait.div_ceil(1_000);
    Some(format!("ish code: {reason}; trying again in {seconds} s"))
}

/// What Ctrl-C acts on in the interactive session: the running turn, if any (it is cancelled and
/// the session goes on), else the session itself (it ends with status 130).
#[derive(Clone, Default)]
pub(crate) struct Interrupts {
    state: Arc<Mutex<InterruptState>>,
    /// Raised when Ctrl-C ends the session.
    pub(crate) leave: CancellationToken,
}

/// What a Ctrl-C did.
#[derive(Debug, PartialEq)]
pub(crate) enum Pressed {
    /// The running turn is being cancelled.
    Cancelled,
    /// A cancelled turn is still winding down: nothing more to do.
    AlreadyHandled,
    /// The session is idle: it ends.
    Leave,
}

#[derive(Default)]
struct InterruptState {
    turn: Option<CancellationToken>,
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
            None => {
                self.leave.cancel();
                Pressed::Leave
            }
        }
    }

    /// Starts a turn: the token Ctrl-C cancels.
    pub(crate) fn begin_turn(&self) -> CancellationToken {
        let token = CancellationToken::new();
        self.state.lock().unwrap().turn = Some(token.clone());
        token
    }

    pub(crate) fn end_turn(&self) {
        self.state.lock().unwrap().turn = None;
    }
}

/// What the session says when a turn failed: the error, and what became of the turn's work. The
/// conversation keeps what the turn had done; `/undo` takes both back.
pub(crate) fn failed_turn(error: &str) -> String {
    format!(
        "ish code: the turn failed: {error}\nish code: the conversation keeps what it did. Files it changed stay changed; /undo takes the turn back."
    )
}

async fn eval_jsonl(agent: &CodingAgent, path: &str) -> Result<(), Failed> {
    let content = std::fs::read_to_string(path).map_err(|e| Failed::config(e.to_string()))?;
    for (i, line) in content.lines().enumerate() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let case: Value =
            serde_json::from_str(l).map_err(|e| Failed::config(format!("line {}: {e}", i + 1)))?;
        let prompt = case
            .get("input")
            .and_then(Value::as_str)
            .ok_or_else(|| Failed::config(format!("line {}: missing string input", i + 1)))?;
        run_prompt(agent, prompt).await?;
    }
    Ok(())
}

fn write_rpc(output: &mut impl Write, value: &Value) -> Result<(), String> {
    serde_json::to_writer(&mut *output, value).map_err(|e| e.to_string())?;
    output.write_all(b"\n").map_err(|e| e.to_string())?;
    output.flush().map_err(|e| e.to_string())
}

/// `ish code serve-mcp`: one tool, `run`, over line-delimited JSON-RPC on stdin and stdout. A signal ends it with
/// status 130, after the running call was cancelled and answered; a second signal ends ish without waiting for that.
async fn serve_mcp(agent: &CodingAgent, stop: &CancellationToken) -> Result<(), String> {
    let input = io::BufReader::new(io::stdin());
    serve_mcp_on(agent, input, io::stdout(), stop).await
}

/// The JSON-RPC error response to the request `id`.
fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

/// The longest line a client may send, in bytes without its end.
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

/// How many requests may wait while a call runs.
const MAX_WAITING: usize = 256;

/// One line of the input.
enum Line {
    Text(String),
    TooLong,
}

/// The next line of `input`; `None` at its end. Of a line that is too long nothing is kept.
fn read_line(input: &mut impl BufRead) -> io::Result<Option<Line>> {
    let mut line = Vec::new();
    let most = MAX_LINE_BYTES as u64 + 2;
    if io::Read::take(&mut *input, most).read_until(b'\n', &mut line)? == 0 {
        return Ok(None);
    }
    let ended = line.pop_if(|byte| *byte == b'\n').is_some();
    line.pop_if(|byte| ended && *byte == b'\r');
    if line.len() > MAX_LINE_BYTES {
        if !ended {
            input.skip_until(b'\n')?;
        }
        return Ok(Some(Line::TooLong));
    }
    String::from_utf8(line)
        .map(|text| Some(Line::Text(text)))
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "the input is not UTF-8"))
}

/// The reply to a line that is too long: what it asked, and with which id, is not read.
fn too_long() -> Value {
    rpc_error(
        &Value::Null,
        -32600,
        &format!("a line must be at most {MAX_LINE_BYTES} bytes"),
    )
}

/// The reply to a request that is not run; `None` for a line that asks for none.
fn not_run(line: &str, why: &str) -> Option<Value> {
    let message: Value = serde_json::from_str(line).ok()?;
    message.get("method")?;
    Some(rpc_error(message.get("id")?, -32000, why))
}

/// The lines a client sends, read on a thread of their own so that they are heard while a call runs.
struct McpInput {
    lines: tokio::sync::mpsc::Receiver<Result<Line, String>>,
    /// Requests that came while a call ran, in their order.
    waiting: VecDeque<String>,
    /// Cancelled: the running call ends and no more are taken.
    stop: CancellationToken,
    open: bool,
    /// Why the input could not be read.
    failed: Option<String>,
}

impl McpInput {
    fn new(input: impl BufRead + Send + 'static, stop: &CancellationToken) -> Self {
        let (send, lines) = tokio::sync::mpsc::channel(16);
        std::thread::spawn(move || {
            let mut input = input;
            while let Some(line) = read_line(&mut input).transpose() {
                let failed = line.is_err();
                if send.blocking_send(line.map_err(|e| e.to_string())).is_err() || failed {
                    return;
                }
            }
        });
        McpInput {
            lines,
            waiting: VecDeque::new(),
            stop: stop.clone(),
            open: true,
            failed: None,
        }
    }

    /// The next line to serve; `None` when there is none left, or the server is to stop.
    async fn next(&mut self) -> Option<Line> {
        if self.stop.is_cancelled() {
            return None;
        }
        if let Some(line) = self.waiting.pop_front() {
            return Some(Line::Text(line));
        }
        if !self.open {
            return None;
        }
        tokio::select! {
            _ = self.stop.cancelled() => None,
            line = self.lines.recv() => match line? {
                Ok(line) => Some(line),
                Err(error) => {
                    self.failed = Some(error);
                    None
                }
            },
        }
    }

    /// Answers what was read and will not be run, after the server was told to stop.
    fn refuse_the_rest(&mut self, output: &mut impl Write) -> Result<(), String> {
        let read = std::iter::from_fn(|| match self.lines.try_recv() {
            Ok(Ok(Line::Text(line))) => Some(line),
            _ => None,
        });
        let why = "ish is ending; the request was not run";
        for line in std::mem::take(&mut self.waiting).into_iter().chain(read) {
            if let Some(reply) = not_run(&line, why) {
                write_rpc(output, &reply)?;
            }
        }
        Ok(())
    }

    /// Runs `prompt` for the request `id` while the client is still heard. The run is cancelled when the client takes
    /// the request back (`None`: it is then not answered) and when the server is to stop; a client that closed its
    /// input still gets its answers, each run within its own limits.
    async fn run(
        &mut self,
        agent: &CodingAgent,
        id: &Value,
        prompt: &str,
        output: &mut impl Write,
    ) -> Result<Option<Value>, String> {
        let cancel = self.stop.child_token();
        let run = agent.runner().run_with_session_history_cancellable(
            trace_id(),
            Some(agent.system_prompt().to_string()),
            prompt.to_string(),
            None,
            None,
            Some(cancel.clone()),
        );
        tokio::pin!(run);
        let mut taken_back = false;
        let outcome = loop {
            tokio::select! {
                outcome = &mut run => break outcome,
                line = self.lines.recv(), if self.open => match line {
                    Some(Ok(Line::Text(line))) => match taken_back_request(&line) {
                        Some(request) if request == *id => {
                            taken_back = true;
                            cancel.cancel();
                        }
                        // One that waits for its turn is not run at all.
                        Some(request) => self.waiting.retain(|line| !is_call(line, &request)),
                        None if self.waiting.len() < MAX_WAITING => self.waiting.push_back(line),
                        None => {
                            let why = format!("{MAX_WAITING} requests are waiting already");
                            if let Some(reply) = not_run(&line, &why) {
                                write_rpc(output, &reply)?;
                            }
                        }
                    },
                    Some(Ok(Line::TooLong)) => write_rpc(output, &too_long())?,
                    Some(Err(error)) => {
                        self.failed = Some(error);
                        self.open = false;
                        cancel.cancel();
                    }
                    None => self.open = false,
                },
            }
        };
        if taken_back {
            return Ok(None);
        }
        let (text, failed) = match outcome {
            Ok(r) if matches!(r.stop_reason, StopReason::Cancelled) => {
                ("the run was cancelled before it finished".to_string(), true)
            }
            Ok(r) => (r.content, false),
            Err(error) => (error, true),
        };
        Ok(Some(
            json!({"content":[{"type":"text","text":text}],"isError":failed}),
        ))
    }
}

/// The request a `notifications/cancelled` line takes back.
fn taken_back_request(line: &str) -> Option<Value> {
    let message: Value = serde_json::from_str(line).ok()?;
    let cancels = message.get("id").is_none() && message["method"] == "notifications/cancelled";
    cancels
        .then(|| message.pointer("/params/requestId").cloned())
        .flatten()
}

/// Whether `line` is the tool call with the id `id`.
fn is_call(line: &str, id: &Value) -> bool {
    serde_json::from_str::<Value>(line)
        .is_ok_and(|message| message["method"] == "tools/call" && message.get("id") == Some(id))
}

/// [`serve_mcp`] reading requests from `input` and writing responses to `output`, until the input ends or `stop` is
/// cancelled. A request that cannot be served is answered with an error and the server keeps serving; a failed run is a
/// tool result with `isError`; a notification (no `id`) is never answered. Only a failure to read the input or write a
/// response ends it early.
async fn serve_mcp_on(
    agent: &CodingAgent,
    input: impl BufRead + Send + 'static,
    mut output: impl Write,
    stop: &CancellationToken,
) -> Result<(), String> {
    let mut input = McpInput::new(input, stop);
    while let Some(line) = input.next().await {
        let Line::Text(line) = line else {
            write_rpc(&mut output, &too_long())?;
            continue;
        };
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
        let Some(id) = req.get("id").cloned() else {
            // A notification (`notifications/initialized`, `notifications/cancelled`, ...).
            continue;
        };
        if id.is_null() {
            let error = rpc_error(&id, -32600, "a request's id must not be null");
            write_rpc(&mut output, &error)?;
            continue;
        }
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
                (Some("run"), Some(prompt)) => {
                    match input.run(agent, &id, prompt, &mut output).await? {
                        Some(result) => Ok(result),
                        None => continue,
                    }
                }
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
    if stop.is_cancelled() {
        input.refuse_the_rest(&mut output)?;
    }
    input.failed.map_or(Ok(()), Err)
}

/// Entry point of `ish code`: `args` are the arguments after `code`.
/// Returns the process exit code.
pub async fn main_with_args(args: Vec<String>) -> i32 {
    // (what follows `--` is the prompt, whatever it spells)
    let flags = args.split(|arg| arg == "--").next().unwrap_or_default();
    let wants_json = flags
        .windows(2)
        .any(|pair| pair[0] == "--output-format" && pair[1] == "json")
        || flags.iter().any(|arg| arg == "--output-format=json");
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
        "help" | "version" | "settings" | "login" | "logout" | "status" | "trust"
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
        "trust" => {
            let env = Arc::new(process_env);
            let mut input = io::BufReader::new(io::stdin());
            return match crate::trust::run(&options, env, &mut input, &mut io::stdout()) {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("ish code: {error}");
                    1
                }
            };
        }
        "serve-acp" if options.login => return crate::login::run(&options),
        "serve-acp" => {
            return match crate::acp::serve_stdio(&options).await {
                Ok(false) => 0,
                Ok(true) => headless::EXIT_INTERRUPTED,
                Err(error) => {
                    eprintln!("ish code: {error}");
                    1
                }
            }
        }
        _ => {}
    }
    run_with_model(
        options,
        None,
        io::BufReader::new(io::stdin()),
        Arc::new(process_env),
    )
    .await
}

/// The interactive session, `eval` and `serve-mcp` with `model` in place of
/// the provider model the settings name, the interactive session reading `input`, and `env` in
/// place of the process environment (tests).
#[doc(hidden)]
pub async fn run_with_model(
    options: Options,
    model: Option<Arc<dyn ish_models::ModelBackend>>,
    input: impl BufRead + Send + 'static,
    env: crate::acp::EnvFn,
) -> i32 {
    let result = async {
        if options.command == "code" {
            let left = crate::terminal::interactive(&options, model, env, input).await?;
            return Ok(if left { headless::EXIT_INTERRUPTED } else { 0 });
        }
        let agent = make_agent(&options, model, &*env).map_err(Failed::config)?;
        // Listening before there is a container: a signal from here on ends the command, which removes it.
        let stop = CancellationToken::new();
        let interrupted = headless::stop_on_signal(stop.clone());
        let work = async {
            match options.command.as_str() {
                "eval" => {
                    let path = options.prompt.as_deref();
                    let path = path.ok_or_else(|| Failed::config("eval requires a JSONL path"))?;
                    let done = headless::until_stopped(&stop, eval_jsonl(&agent, path)).await;
                    done.unwrap_or(Ok(())).map(|()| 0)
                }
                // (It hears `stop` itself: a running call is cancelled and answered.)
                "serve-mcp" => serve_mcp(&agent, &stop)
                    .await
                    .map(|()| 0)
                    .map_err(Failed::other),
                other => Err(Failed::config(format!("unknown command: {other}"))),
            }
        };
        let starting = headless::until_stopped(&stop, agent.start_container()).await;
        let result = match starting {
            None => Ok(0),
            // A start that failed may have made one all the same: it is closed below like any other.
            Some(Err(error)) => Err(Failed::config(format!(
                "{}: {error}",
                ish_caps::backend::SANDBOX_UNAVAILABLE
            ))),
            Some(Ok(())) => work.await,
        };
        let result = result.map(|code| match interrupted.load(Ordering::SeqCst) {
            true => headless::EXIT_INTERRUPTED,
            false => code,
        });
        for warning in agent.close().await {
            eprintln!("ish code: warning: {warning}");
        }
        result
    }
    .await;
    match result {
        Ok(code) => code,
        Err(failed) => {
            eprintln!("ish code: {}", failed.message);
            failed.exit
        }
    }
}

pub const HELP: &str = "ish code [code] | run <prompt> | run --task-file <path|-> | settings | eval <jsonl> | serve-acp | serve-mcp
                 login | logout | status | trust [path] [--remove]

Trust: a folder's .ish/settings.json starts MCP servers, runs hooks and allows calls only once you trust it. `ish code trust`
  shows what it asks for and asks you; `--remove` takes every answer about the folder back. The interactive session asks
  as well; `run`, `eval` and input that is not a terminal never ask and trust nothing.

Sign-in: `ish code login` asks for the provider and its key and stores it (macOS Keychain, Windows Credential Manager,
  elsewhere a file only you can read) for the provider's address; `logout` removes it; `status` says where the key comes
  from. A variable wins over a stored key. ISH_CREDENTIAL_STORE=file keeps keys in the file on every system.
  `serve-acp ... --login` is the same login, as ACP clients start it.

Headless task run (no prompts, all tools auto-run, task text passed as written):
  ish code run --task-file TASK.md --workspace DIR --model MODEL --output-format json
  cat TASK.md | ish code run --task-file - --workspace DIR --model MODEL --output-format json
  ish code settings --format json [same options as run]
  A prompt that begins with `-` goes last, after `--`: ish code run [options] -- \"- fix the list\"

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
  --trajectory PATH             ISH_TRAJECTORY (default: none)
  --log-dir PATH                ISH_LOG_DIR (default: none)
  --isolated[=force]            the run is inside a container (checked), or force for a VM
  --sandbox MODE                ISH_SANDBOX: workspace (commands write only there, no network), workspace_network,
                                container, container_network (commands and file tools run in a container of docker or
                                podman that has the project folder), off (default: workspace; off for run and eval)
  --sandbox-image IMAGE         ISH_SANDBOX_IMAGE: what the container is made of (default: buildpack-deps:bookworm, about
                                1 GB to download once)
Other: --workspace, -w PATH; --mode auto|ask|readonly|plan (plan: a session's); --output-format text|json; --max-turns N (default: none);
  --planner, --subagents, --skills, --context-tools (off by default); --db PATH; --format json (settings);
  --resume ID (go on with a stored session); --version, -V; --help, -h
Exit status: 0 finished (any stop reason), 1 the run failed for another reason (a tool, the --db store), 2 bad configuration
  or usage, 3 provider failure, 4 context overflow, 130 interrupted (a second signal ends ish without waiting, once containers are removed).";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::tests::typed;
    use ish_data_plane::types::ChatMessage;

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
    fn a_refused_mode_names_plan_where_a_command_takes_it() {
        let refused = |command: &str| {
            let args = [command, "--mode", "other"];
            parse_options_from(args.iter().map(|a| a.to_string())).unwrap_err()
        };
        for command in ["code", "serve-acp"] {
            let error = refused(command);
            assert!(error.contains("'readonly', 'plan'."), "{command}: {error}");
        }
        let error = refused("run");
        assert!(error.ends_with("'readonly'."), "{error}");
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

    #[test]
    fn what_follows_two_dashes_is_the_prompt_even_when_it_begins_with_a_dash() {
        let parse = |args: &[&str]| parse_options_from(args.iter().map(|a| a.to_string()));
        for text in ["- fix the list", "--model", "--help", "--"] {
            let options = parse(&["run", "--model", "m", "--", text]).unwrap();
            assert_eq!(options.command, "run");
            assert_eq!(options.prompt.as_deref(), Some(text));
            assert_eq!(options.flags.model.as_deref(), Some("m"));
        }
        assert_eq!(
            parse(&["eval", "--", "-cases.jsonl"]).unwrap().prompt,
            Some("-cases.jsonl".into())
        );
        assert!(parse(&["run", "--"])
            .unwrap_err()
            .contains("run requires a prompt"));
        assert!(parse(&["run", "one", "--", "-two"])
            .unwrap_err()
            .contains("unexpected argument: -two"));
        assert!(parse(&["run", "--", "-one", "--max-turns"])
            .unwrap_err()
            .contains("unexpected argument: --max-turns"));
        assert!(parse(&["serve-mcp", "--", "x"]).is_err());
        assert!(HELP.contains("after `--`"));
    }

    #[test]
    fn ctrl_c_cancels_the_running_turn_and_between_turns_ends_the_session() {
        let interrupts = Interrupts::default();
        let turn = interrupts.begin_turn();
        assert_eq!(interrupts.interrupt(), Pressed::Cancelled);
        assert!(turn.is_cancelled());
        // A second one while the cancelled turn winds down ends nothing.
        assert_eq!(interrupts.interrupt(), Pressed::AlreadyHandled);
        interrupts.end_turn();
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
            typed(
                model,
                &folder.0,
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
    async fn ctrl_c_ends_the_running_command_and_the_session_takes_the_next_prompt() {
        let folder = Folder(std::env::temp_dir().join(format!("ish-code-ctrl-c-{}", trace_id())));
        std::fs::create_dir_all(&folder.0).unwrap();
        // The command appends a line every tenth of a second for as long as it lives.
        let model = Arc::new(Busy {
            command: "while :; do echo tick >> ticks; sleep 0.1; done".into(),
            seen: Mutex::new(Vec::new()),
        });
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
        typed(model.clone(), &workspace, "auto", input, &interrupts)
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
        let (_, folder) = agent_in("failed-turn", model.clone());
        let input = io::Cursor::new(b"first\nsecond\n/exit\n".to_vec());
        let interrupts = Interrupts::default();
        let workspace = folder.0.clone();
        typed(model.clone(), &workspace, "auto", input, &interrupts)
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
            json!({"jsonrpc":"2.0","id":null,"method":"ping"}),
        ];
        let input: String = requests.iter().map(|r| format!("{r}\n")).collect();
        let mut output = Vec::new();
        let input = io::Cursor::new(input.into_bytes());
        serve_mcp_on(&agent, input, &mut output, &CancellationToken::new())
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
            [1, 2, 3, 4, 5, 6]
                .map(|id| json!(id))
                .into_iter()
                .chain([Value::Null])
                .collect::<Vec<_>>()
        );
        assert_eq!(replies[6]["error"]["code"], -32600);
        assert_eq!(replies[0]["error"]["code"], -32602);
        assert_eq!(replies[1]["error"]["code"], -32602);
        assert_eq!(replies[2]["result"]["isError"], true);
        assert_eq!(replies[3]["result"]["isError"], false);
        assert_eq!(replies[3]["result"]["content"][0]["text"], "ok");
        assert_eq!(replies[4]["error"]["code"], -32601);
        assert_eq!(replies[5]["result"], json!({}));
    }

    /// A model that answers "ok" after `delay`; `stop`, when given, is cancelled while it works.
    struct Slow {
        delay: std::time::Duration,
        /// Only its first answer takes that long.
        only_first: bool,
        answers: std::sync::atomic::AtomicUsize,
        stop: Option<CancellationToken>,
    }

    #[async_trait::async_trait]
    impl ish_models::ModelBackend for Slow {
        async fn generate(
            &self,
            _history: &[ChatMessage],
        ) -> Result<ish_data_plane::types::ModelResponse, String> {
            if let Some(stop) = &self.stop {
                // (The lines after this call's are read by then.)
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                stop.cancel();
            }
            let answered = self
                .answers
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if answered == 0 || !self.only_first {
                tokio::time::sleep(self.delay).await;
            }
            let mut reply = ish_models::MockModel::new(Vec::new()).generate(&[]).await?;
            reply.content = Some("ok".into());
            Ok(reply)
        }
    }

    /// What `serve-mcp` answers to `input` with a [`Slow`] model.
    async fn served(
        input: String,
        delay_secs: u64,
        only_first: bool,
        stop: Option<CancellationToken>,
    ) -> Vec<Value> {
        let folder = Folder(std::env::temp_dir().join(format!("ish-code-mcp-{}", trace_id())));
        std::fs::create_dir_all(&folder.0).unwrap();
        let token = stop.clone().unwrap_or_default();
        let model = Arc::new(Slow {
            delay: std::time::Duration::from_secs(delay_secs),
            only_first,
            answers: 0.into(),
            stop,
        });
        let agent = create_coding_agent(model, &folder.0, CodingAgentOptions::default()).unwrap();
        let mut output = Vec::new();
        serve_mcp_on(
            &agent,
            io::Cursor::new(input.into_bytes()),
            &mut output,
            &token,
        )
        .await
        .unwrap();
        let output = String::from_utf8(output).unwrap();
        let replies = output.lines().map(serde_json::from_str);
        replies.map(Result::unwrap).collect()
    }

    fn call(id: u64) -> String {
        format!(
            "{}\n",
            json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"run","arguments":{"prompt":"x"}}})
        )
    }

    #[tokio::test]
    async fn serve_mcp_finishes_what_it_read_after_its_input_ended() {
        let replies = served(format!("{}{}", call(1), call(2)), 3, false, None).await;
        assert_eq!(replies.len(), 2, "{replies:?}");
        for (reply, id) in replies.iter().zip(1..) {
            assert_eq!(reply["id"], id);
            assert_eq!(reply["result"]["isError"], false, "{reply}");
        }
    }

    #[tokio::test]
    async fn serve_mcp_told_to_stop_answers_the_requests_it_will_not_run() {
        let stop = CancellationToken::new();
        let replies = served(
            format!("{}{}{}", call(1), call(2), call(3)),
            30,
            false,
            Some(stop),
        )
        .await;
        let ids: Vec<_> = replies.iter().map(|reply| reply["id"].clone()).collect();
        assert_eq!(ids, [1, 2, 3].map(|id| json!(id)), "{replies:?}");
        assert_eq!(replies[0]["result"]["isError"], true);
        assert_eq!(replies[2]["error"]["code"], -32000);
    }

    #[tokio::test]
    async fn serve_mcp_refuses_a_line_that_is_too_long_and_serves_the_next() {
        let long = "x".repeat(MAX_LINE_BYTES + 1);
        let ping = json!({"jsonrpc":"2.0","id":1,"method":"ping"});
        let replies = served(format!("{long}\n{ping}\n"), 0, false, None).await;
        assert_eq!(replies.len(), 2, "{replies:?}");
        assert_eq!(replies[0]["error"]["code"], -32600);
        let said = replies[0]["error"]["message"].as_str().unwrap();
        assert!(said.contains("at most"), "{said}");
        assert_eq!(replies[1]["id"], 1);
    }

    #[tokio::test]
    async fn serve_mcp_keeps_only_so_many_requests_waiting() {
        let calls = MAX_WAITING as u64 + 3;
        let input: String = (1..=calls).map(call).collect();
        let replies = served(input, 1, true, None).await;
        assert_eq!(replies.len() as u64, calls);
        let refused: Vec<_> = replies
            .iter()
            .filter(|reply| reply["error"]["code"] == -32000)
            .map(|reply| reply["id"].clone())
            .collect();
        assert_eq!(
            refused,
            [calls - 1, calls].map(|id| json!(id)),
            "{replies:?}"
        );
    }

    #[test]
    fn a_failed_turn_says_what_became_of_its_work() {
        let said = failed_turn("the provider refused");
        assert!(
            said.contains("the turn failed: the provider refused"),
            "{said}"
        );
        assert!(said.contains("/undo takes the turn back"), "{said}");
    }
}
