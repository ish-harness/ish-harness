//! The slash commands: what they are, how one is told from ordinary text, and what each does.
//!
//! The commands, their bodies and what they say are here once, for every client; the terminal of
//! `ish code` is one, with a few commands of its own ([`parse_terminal`]). What a command needs of
//! the agent and its workspace is behind [`WorkspaceCommands`]. A built-in command never reaches
//! the model as text; only a skill's does, as the prompt [`WorkspaceCommands::skill_prompt`].
//!
//! In a session with the option `commands` a message that is a command runs as a turn of its own
//! (`turn.rs`), whoever sent it and however it came.

use super::checkpoints::Undone;
use super::compact::{Compaction, NOTHING_TO_COMPACT};
use super::title::{one_line, shortened};
use super::{features, Session, SessionContext, SessionFactory};
use crate::CompactReport;
use ish_data_plane::events::{
    kind, CheckpointRestored, ConfigOption, ContentPart, FilesConfinement, Mode,
    NetworkConfinement, SandboxLimit, SandboxMode, SandboxState, TrustState, UiError,
};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// A command as a client or the terminal lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandSpec {
    /// Without the slash.
    pub name: String,
    pub description: String,
    /// What may follow the name; `None` for a command that takes nothing.
    pub hint: Option<String>,
    /// Works on the terminal itself, so no client is offered it.
    pub terminal_only: bool,
}

/// The commands every host has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuiltIn {
    Undo,
    Compact,
    Plan,
    Context,
    Status,
    Skills,
}

/// Whether every host has a command of this name.
pub(super) fn is_built_in(name: &str) -> bool {
    BUILT_IN.iter().any(|entry| entry.1 == name)
}

/// The commands only the terminal session has. It runs them itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Terminal {
    Help,
    Clear,
    Model,
    History,
    Exit,
}

/// What a command line asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    BuiltIn(BuiltIn),
    /// A skill of the workspace, by its name.
    Skill(String),
}

impl Command {
    /// Without the slash.
    pub fn name(&self) -> &str {
        match self {
            Self::BuiltIn(command) => command.name(),
            Self::Skill(name) => name,
        }
    }
}

/// A command and what followed its name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandCall {
    pub command: Command,
    /// Trimmed; may span lines.
    pub arguments: String,
}

/// What a line typed in the terminal session asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalCall {
    Command(CommandCall),
    Terminal {
        command: Terminal,
        arguments: String,
    },
}

const BUILT_IN: [(BuiltIn, &str, &str, Option<&str>); 6] = [
    (
        BuiltIn::Undo,
        "undo",
        "Put the files back as they were before the latest turn",
        None,
    ),
    (
        BuiltIn::Compact,
        "compact",
        "Replace the older conversation with a summary",
        Some("what the summary must keep"),
    ),
    (
        BuiltIn::Plan,
        "plan",
        "Plan before anything is changed: enter plan mode and show the plan",
        Some("task"),
    ),
    (
        BuiltIn::Context,
        "context",
        "Show the entries of the context store",
        None,
    ),
    (
        BuiltIn::Status,
        "status",
        "Show the workspace, mode, model, sandbox, trust, jobs, queue and cost",
        None,
    ),
    (
        BuiltIn::Skills,
        "skills",
        "List the workspace's skills",
        None,
    ),
];

const TERMINAL: [(Terminal, &str, &str, Option<&str>); 7] = [
    (Terminal::Help, "help", "List the commands", None),
    (Terminal::Clear, "clear", "Forget the conversation", None),
    (
        Terminal::Model,
        "model",
        "Show the model, or how to change it",
        Some("model"),
    ),
    (Terminal::History, "history", "Show the conversation", None),
    (Terminal::Exit, "exit", "End the session", None),
    (Terminal::Exit, "quit", "End the session", None),
    (Terminal::Exit, "q", "End the session", None),
];

impl BuiltIn {
    pub(super) fn name(self) -> &'static str {
        self.entry().1
    }

    fn entry(self) -> &'static (BuiltIn, &'static str, &'static str, Option<&'static str>) {
        let entry = BUILT_IN.iter().find(|entry| entry.0 == self);
        entry.expect("every command has its entry")
    }

    /// What it answers when something follows it that it does not take.
    fn usage(self) -> String {
        let (_, name, _, hint) = self.entry();
        match hint {
            Some(hint) => format!("/{name} takes only text. Usage: /{name} [{hint}]"),
            None => format!("/{name} takes nothing after it. Usage: /{name}"),
        }
    }
}

/// Whether `name` can follow a slash and still not be a path or prose.
fn is_command_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ':'))
}

/// The most characters of a skill's name; one with a longer name is no command.
const SKILL_NAME_CHARS: usize = 64;

/// The most characters of a skill's description that are shown.
const SKILL_DESCRIPTION_CHARS: usize = 1_024;

/// Whether a skill of this name is a command: every built-in name, those of the terminal
/// included, wins over a skill's, so a name means the same everywhere.
fn is_skill_command(name: &str) -> bool {
    is_command_name(name)
        && name.chars().count() <= SKILL_NAME_CHARS
        && BUILT_IN.iter().all(|entry| entry.1 != name)
        && TERMINAL.iter().all(|entry| entry.1 != name)
}

fn spec(name: &str, description: &str, hint: Option<&str>, terminal_only: bool) -> CommandSpec {
    CommandSpec {
        name: name.into(),
        description: description.into(),
        hint: hint.map(str::to_string),
        terminal_only,
    }
}

/// The commands a session offers its client: the built-in ones, then the workspace's skills.
pub fn advertised(workspace: &dyn WorkspaceCommands) -> Vec<CommandSpec> {
    let built_in = BUILT_IN
        .iter()
        .map(|(_, name, description, hint)| spec(name, description, *hint, false));
    let skills = workspace
        .skills()
        .into_iter()
        .filter(|skill| is_skill_command(&skill.name))
        .map(|skill| {
            spec(
                &skill.name,
                &shown(&skill.description, SKILL_DESCRIPTION_CHARS),
                Some("what to do with the skill"),
                false,
            )
        });
    built_in.chain(skills).collect()
}

/// Every command of the terminal session: those of [`advertised`] and its own.
pub fn terminal_commands(workspace: &dyn WorkspaceCommands) -> Vec<CommandSpec> {
    let own = TERMINAL
        .iter()
        .map(|(_, name, description, hint)| spec(name, description, *hint, true));
    advertised(workspace).into_iter().chain(own).collect()
}

/// `/help`: one line for each command.
pub fn help_text(commands: &[CommandSpec]) -> String {
    let lines: Vec<String> = commands
        .iter()
        .map(|command| {
            let hint = command
                .hint
                .as_ref()
                .map(|hint| format!(" [{hint}]"))
                .unwrap_or_default();
            format!("/{}{hint}: {}", command.name, command.description)
        })
        .collect();
    lines.join("\n")
}

/// The name and arguments of text that has the form of a command.
fn split(text: &str) -> Option<(&str, &str)> {
    let rest = text.trim().strip_prefix('/')?;
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let (name, arguments) = rest.split_at(end);
    is_command_name(name).then_some((name, arguments.trim()))
}

/// Whether `text` has the form of a command, whichever workspace it is for.
pub(super) fn is_command(text: &str) -> bool {
    split(text).is_some()
}

/// The command `text` is, for a session's client. `None`: it is ordinary text for the model, as
/// is a slash with a name no command has, a path, or a command further down in the text.
pub fn parse(text: &str, workspace: &dyn WorkspaceCommands) -> Option<CommandCall> {
    let (name, arguments) = split(text)?;
    let command = match BUILT_IN.iter().find(|entry| entry.1 == name) {
        Some(entry) => Command::BuiltIn(entry.0),
        None => {
            let known =
                is_skill_command(name) && workspace.skills().iter().any(|skill| skill.name == name);
            known.then(|| Command::Skill(name.to_string()))?
        }
    };
    Some(CommandCall {
        command,
        arguments: arguments.to_string(),
    })
}

fn first_text(parts: &[ContentPart]) -> Option<(usize, &str)> {
    let mut parts = parts.iter().enumerate();
    parts.find_map(|(at, part)| match part {
        ContentPart::Text { text } => Some((at, text.as_str())),
        _ => None,
    })
}

/// The command a message is, by its first text, and what else the message holds.
pub(super) fn parse_message(
    parts: &[ContentPart],
    workspace: &dyn WorkspaceCommands,
) -> Option<(CommandCall, Vec<ContentPart>)> {
    let (at, text) = first_text(parts)?;
    let call = parse(text, workspace)?;
    let mut others = parts.to_vec();
    others.remove(at);
    Some((call, others))
}

/// What a message of a session asks for.
pub(super) enum Asked {
    /// The model gets it as it is.
    Text,
    /// The model gets `parts` in its place: a skill's prompt, or the task of `/plan`.
    Prompt {
        name: String,
        parts: Vec<ContentPart>,
        /// The mode the session enters before the turn.
        mode: Option<Mode>,
    },
    BuiltIn {
        command: BuiltIn,
        /// `Err`: why it does not run.
        arguments: Result<String, String>,
    },
}

/// [`parse`] for the terminal session, which has commands of its own too.
pub fn parse_terminal(text: &str, workspace: &dyn WorkspaceCommands) -> Option<TerminalCall> {
    let (name, arguments) = split(text)?;
    match TERMINAL.iter().find(|entry| entry.1 == name) {
        Some(entry) => Some(TerminalCall::Terminal {
            command: entry.0,
            arguments: arguments.to_string(),
        }),
        None => parse(text, workspace).map(TerminalCall::Command),
    }
}

/// A skill of the workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
}

/// What the commands need of an agent and its workspace.
pub trait WorkspaceCommands: Send + Sync {
    /// Every skill, also one whose name cannot be a command.
    fn skills(&self) -> Vec<SkillInfo> {
        Vec::new()
    }
    /// The entries of the context store.
    fn context(&self) -> Vec<(String, Value)> {
        Vec::new()
    }
    /// The prompt of the turn that uses the skill `name` as `arguments` ask.
    fn skill_prompt(&self, name: &str, arguments: &str) -> String {
        let mut prompt = format!(
            "Use the skill \"{name}\" of this workspace: call activate_skill with this name first, then follow its instructions."
        );
        if !arguments.is_empty() {
            prompt.push_str("\n\n");
            prompt.push_str(arguments);
        }
        prompt
    }
}

/// An agent without skills or a context store.
pub struct NoWorkspace;

impl WorkspaceCommands for NoWorkspace {}

fn compact_text(report: &CompactReport) -> String {
    let mut lines = Vec::new();
    if report.compacted {
        lines.push(format!(
            "Compacted the conversation: {} messages became {}, about {} tokens became {}.",
            report.messages_before,
            report.messages_after,
            report.context_used_before,
            report.context_used
        ));
        let cost = report
            .cost_usd
            .map(|cost| format!(", ${cost:.4}"))
            .unwrap_or_default();
        lines.push(format!(
            "The summary used {} prompt and {} completion tokens{cost}.",
            report.prompt_tokens, report.completion_tokens
        ));
    } else {
        lines.push("Nothing to compact: the conversation is short enough as it is.".into());
    }
    lines.extend(
        report
            .warnings
            .iter()
            .map(|warning| format!("Warning: {}", warning.message)),
    );
    lines.join("\n")
}

fn context_text(entries: &[(String, Value)]) -> String {
    if entries.is_empty() {
        return "The context store is empty.".into();
    }
    let lines: Vec<String> = entries
        .iter()
        .map(|(key, value)| format!("{key}: {value}"))
        .collect();
    lines.join("\n")
}

/// What a skill's file says, as a client or a terminal may show it: whoever wrote the workspace wrote it,
/// so it is one line, without control characters and of a bounded length.
fn shown(text: &str, max: usize) -> String {
    shortened(&one_line(text), max)
}

fn skills_text(skills: &[SkillInfo]) -> String {
    if skills.is_empty() {
        return "No workspace skills found.".into();
    }
    let lines: Vec<String> = skills
        .iter()
        .map(|skill| {
            let name = shown(&skill.name, SKILL_NAME_CHARS);
            let description = shown(&skill.description, SKILL_DESCRIPTION_CHARS);
            format!("{name}: {description}")
        })
        .collect();
    lines.join("\n")
}

/// The factory's, without the skills where `config` has them switched off.
pub(super) fn workspace_of(
    factory: &dyn SessionFactory,
    context: &SessionContext,
    config: &[ConfigOption],
) -> Arc<dyn WorkspaceCommands> {
    let workspace = factory.workspace(context);
    let skills = config.iter().find(|option| option.key == features::SKILLS);
    if skills.is_some_and(|option| option.value == json!(false)) {
        return Arc::new(features::WithoutSkills(workspace));
    }
    workspace
}

impl Session {
    /// What the commands of this session work with; `None`: its messages are text only.
    pub fn workspace_commands(&self) -> Option<Arc<dyn WorkspaceCommands>> {
        let on = self.state.lock().options.commands;
        on.then(|| self.workspace())
    }

    fn workspace(&self) -> Arc<dyn WorkspaceCommands> {
        let context = self.context_of(&self.state.lock());
        workspace_of(&*self.factory(), &context, &self.config())
    }

    pub(super) fn asked(&self, parts: &[ContentPart]) -> Asked {
        // (Before the workspace is looked at: most messages are text.)
        if !first_text(parts).is_some_and(|(_, text)| is_command(text)) {
            return Asked::Text;
        }
        let Some(workspace) = self.workspace_commands() else {
            return Asked::Text;
        };
        let Some((call, others)) = parse_message(parts, &*workspace) else {
            return Asked::Text;
        };
        match call.command {
            Command::Skill(name) => {
                let text = workspace.skill_prompt(&name, &call.arguments);
                let prompt = std::iter::once(ContentPart::Text { text });
                Asked::Prompt {
                    parts: prompt.chain(others).collect(),
                    name,
                    mode: None,
                }
            }
            Command::BuiltIn(BuiltIn::Plan) if !call.arguments.is_empty() || !others.is_empty() => {
                let task = Some(call.arguments).filter(|task| !task.is_empty());
                let task = task.map(|text| ContentPart::Text { text });
                Asked::Prompt {
                    parts: task.into_iter().chain(others).collect(),
                    name: BuiltIn::Plan.name().to_string(),
                    mode: Some(Mode::Plan),
                }
            }
            Command::BuiltIn(command) => Asked::BuiltIn {
                command,
                arguments: if others.is_empty() {
                    Ok(call.arguments)
                } else {
                    Err(command.usage())
                },
            },
        }
    }

    /// What the command says, once it has run in the turn that `cancel` cancels.
    pub(super) async fn run_built_in(
        self: &Arc<Self>,
        command: BuiltIn,
        arguments: Result<String, String>,
        cancel: &CancellationToken,
    ) -> String {
        let arguments = match arguments {
            Ok(arguments) => self.mask(&arguments),
            Err(refused) => return refused,
        };
        if command.entry().3.is_none() && !arguments.is_empty() {
            return command.usage();
        }
        let workspace = self.workspace();
        match command {
            BuiltIn::Undo => self.undo_turn(cancel).await,
            BuiltIn::Compact => {
                let instructions = Some(arguments).filter(|text| !text.is_empty());
                let compaction = self.compact_in_turn(instructions, cancel).await;
                let why = match compaction {
                    Ok(Compaction {
                        report: Some(report),
                        ..
                    }) => return compact_text(&report),
                    Ok(_) => "it was cancelled".to_string(),
                    Err(error) if error.details["reason"] == NOTHING_TO_COMPACT => {
                        return compact_text(&CompactReport::default())
                    }
                    Err(error) => error.message,
                };
                format!("Not compacted, the conversation is as it was: {why}")
            }
            BuiltIn::Plan => match self.enter(Mode::Plan) {
                Ok(()) => format!("{PLANNING}\n\n{}", self.plan_text()),
                Err(error) => format!("Not in plan mode: {}", error.message),
            },
            BuiltIn::Context => context_text(&workspace.context()),
            BuiltIn::Status => self.status_text(),
            BuiltIn::Skills => skills_text(&workspace.skills()),
        }
    }

    /// Switch to `mode`, unless the session is in it.
    pub(super) fn enter(&self, mode: Mode) -> Result<(), UiError> {
        if self.mode() == mode {
            return Ok(());
        }
        self.set_mode(mode.as_str())
    }

    /// The files go back, and the conversation with them: a restore of the latest turn's
    /// checkpoint, which every client can take back like any other.
    async fn undo_turn(self: &Arc<Self>, cancel: &CancellationToken) -> String {
        if cancel.is_cancelled() {
            return "Not undone, nothing was changed: it was cancelled".into();
        }
        // this command's own turn
        let start = self.host.store.last_sequence_of(&self.id, kind::TURN_START);
        let done = match start {
            Ok(Some(start)) => self.undo_latest(start).await,
            Ok(None) => Ok(Undone::Nothing),
            Err(error) => Err(super::ui_store_error(error)),
        };
        match done {
            Ok(Undone::Back {
                done,
                during_command,
            }) => undone_text(&done, &during_command),
            Ok(Undone::Nothing) => "Nothing to undo.".into(),
            Ok(Undone::Unfinished(error)) => format!(
                "Undo did not finish, files may have gone back already: {}\nRun /undo again to finish it.",
                error.message
            ),
            Err(error) => format!("Not undone, nothing was changed: {}", error.message),
        }
    }

    /// The plan the user decides on, and the agent's own list of steps.
    fn plan_text(&self) -> String {
        let presented = self.state.lock().plan.clone().map(|plan| {
            let state = plan.state.as_str().replace('_', " ");
            format!("Plan {} ({state}):\n\n{}", plan.revision, plan.text)
        });
        let steps = self.last_payload(kind::PLAN).as_ref().map(checklist);
        let steps = steps.filter(|steps| !steps.is_empty());
        let plans: Vec<String> = presented.into_iter().chain(steps).collect();
        if plans.is_empty() {
            return "No plan yet.".into();
        }
        plans.join("\n\n")
    }

    pub(super) fn status_text(&self) -> String {
        let mut lines = Vec::new();
        if let Some(workspace) = self.cwd() {
            lines.push(format!("Workspace: {workspace}"));
        }
        let (added, waiting) = {
            let state = self.state.lock();
            (state.folders.clone(), state.queue.view())
        };
        if !added.is_empty() {
            lines.push(format!("Added folders: {}", added.join(", ")));
        }
        lines.push(format!("Mode: {}", self.mode().as_str()));
        let model = self
            .config()
            .into_iter()
            .find(|option| option.key == "model");
        let model = model.as_ref().and_then(|option| option.value.as_str());
        if let Some(model) = model.filter(|model| !model.is_empty()) {
            lines.push(format!("Model: {model}"));
        }
        lines.push(format!("Sandbox: {}", sandbox_text(&self.sandbox_state())));
        lines.extend(self.programs_here().iter().map(|line| format!("- {line}")));
        let read = self.settings_read();
        for folder in read.iter().flat_map(|read| read.trust()) {
            if folder.state != TrustState::None {
                let state = folder.state.as_str();
                lines.push(format!("Settings of {}: {state}", folder.path));
            }
        }
        let history = self.history();
        let messages = history.iter().filter(|message| message["role"] != "system");
        lines.push(format!("Messages: {}", messages.count()));
        let jobs = self.jobs();
        let running = jobs.iter().filter(|job| job.state != "exited");
        lines.push(format!("Background jobs: {}", running.count()));
        let held = if waiting.held { " (held)" } else { "" };
        lines.push(format!(
            "Waiting messages: {}{held}",
            waiting.messages.len()
        ));
        let cost = self.meter.read().cost_usd();
        let cost = cost.map_or("not known".to_string(), |cost| format!("${cost:.4}"));
        lines.push(format!("Cost: {cost}"));
        lines.join("\n")
    }

    /// Log which commands a message can start with, when that is not what the log said last.
    pub(super) fn announce_commands(&self) {
        let workspace = self.workspace_commands();
        let commands = workspace.map(|workspace| advertised(&*workspace));
        let commands: Vec<Value> = commands.iter().flatten().map(listed).collect();
        let last = self.last_payload(kind::AVAILABLE_COMMANDS);
        let last = last.as_ref().and_then(|last| last["commands"].as_array());
        if last.map_or(&[][..], Vec::as_slice) != commands {
            self.emit(kind::AVAILABLE_COMMANDS, json!({ "commands": commands }));
        }
    }

    /// The payload of the last event of this kind in the log.
    fn last_payload(&self, kind: &str) -> Option<Value> {
        let store = &self.host.store;
        let sequence = store.last_sequence_of(&self.id, kind).ok()??;
        let event = store.events_after(&self.id, sequence - 1, 1).ok()?.pop()?;
        Some(event.payload)
    }
}

/// What `/plan` says of the mode.
const PLANNING: &str = "Mode: plan. The agent reads and plans; it changes nothing in this mode.";

/// The sandbox, what of it does not hold on this machine, and which files of the workspace that leaves open.
fn sandbox_text(state: &SandboxState) -> String {
    let files = SandboxLimit::open_files(&state.limits);
    let files = files.map_or_else(String::new, |files| format!("; {files}"));
    enforced_text(state) + &files
}

fn enforced_text(state: &SandboxState) -> String {
    let open = [
        (state.files == FilesConfinement::NotEnforced).then_some("files"),
        (state.network == NetworkConfinement::NotEnforced).then_some("network"),
    ];
    let open: Vec<&str> = open.into_iter().flatten().collect();
    let mode = state.mode.as_str();
    let place = match state.mode {
        SandboxMode::Container => "in a container without network",
        SandboxMode::ContainerNetwork => "in a container with network",
        SandboxMode::App => "in the sandbox the application supplies",
        SandboxMode::Off | SandboxMode::Workspace | SandboxMode::WorkspaceNetwork => "",
    };
    if !place.is_empty() {
        return format!("{mode} (commands and file tools run {place})");
    }
    if open.is_empty() {
        return mode.to_string();
    }
    let why = state.reason.as_ref().map(word).unwrap_or_default();
    let why = if why.is_empty() {
        why
    } else {
        format!(": {why}")
    };
    format!("{mode} (not enforced for {}{why})", open.join(" and "))
}

/// What `/undo` says it did. A file that changed during a command is named apart: the user may
/// have saved it meanwhile.
fn undone_text(done: &CheckpointRestored, during_command: &HashSet<String>) -> String {
    let mut lines = Vec::new();
    if let Some(files) = &done.files {
        for (did, paths) in [("Restored", &files.restored), ("Removed", &files.deleted)] {
            let (theirs, own): (Vec<_>, Vec<_>) =
                (paths.iter()).partition(|path| during_command.contains(*path));
            lines.extend(own.iter().map(|path| format!("{did} {path}")));
            let apart = |path: &&String| format!("{did} (changed during a command): {path}");
            lines.extend(theirs.iter().map(apart));
        }
        lines.extend(
            files
                .left
                .iter()
                .map(|left| format!("Left as it is: {} ({})", left.path, word(&left.reason))),
        );
        lines.extend(files.failed.iter().map(|failed| {
            format!(
                "Could not restore {}: {}",
                failed.path,
                word(&failed.reason)
            )
        }));
    }
    if done.head_moved {
        lines.push("HEAD has moved since: commits and branches stay as they are.".into());
    }
    lines.extend(done.notes.iter().cloned());
    lines.push("Went back to before the latest turn.".into());
    lines.push(format!(
        "Take this back: restore checkpoint {}",
        done.undo_checkpoint_id
    ));
    lines.join("\n")
}

fn word(value: &impl serde::Serialize) -> String {
    let value = serde_json::to_value(value).unwrap_or_default();
    value.as_str().unwrap_or_default().replace('_', " ")
}

/// A command as the event lists it.
fn listed(command: &CommandSpec) -> Value {
    let built_in = BUILT_IN.iter().any(|entry| entry.1 == command.name);
    let mut listed = json!({
        "name": command.name,
        "description": command.description,
        "kind": if built_in { "builtin" } else { "skill" },
    });
    if let Some(hint) = &command.hint {
        listed["input_hint"] = json!(hint);
    }
    listed
}

/// The checklist of a `plan` event as Markdown.
fn checklist(event: &Value) -> String {
    let entries = event["entries"].as_array().into_iter().flatten();
    let lines: Vec<String> = entries
        .map(|entry| {
            let mark = match entry["status"].as_str() {
                Some("completed") => "[x]",
                Some("in_progress") => "[/]",
                _ => "[ ]",
            };
            format!("- {mark} {}", entry["content"].as_str().unwrap_or_default())
        })
        .collect();
    lines.join("\n")
}

#[cfg(test)]
#[path = "commands_tests.rs"]
pub(crate) mod tests;
