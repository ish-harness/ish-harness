//! The slash commands: what they are, how one is told from ordinary text, and what each does.
//!
//! The terminal session of `ish code` and a session's client run the same commands. Each side is a
//! [`CommandHost`]: it knows its conversation (what `/compact`, `/status` and `/undo` act on) and
//! the [`WorkspaceCommands`] of its agent. The commands, their bodies and what they say are here
//! once. A command never reaches the model as text; only a skill's does, as the prompt [`run`]
//! returns for it.
//!
//! In a session with the option `commands` a message that is a command runs as a turn of its own
//! (`turn.rs`), whoever sent it and however it came.

use super::Session;
use crate::CompactReport;
use async_trait::async_trait;
use ish_data_plane::events::{kind, ContentPart};
use serde_json::{json, Value};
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
    (BuiltIn::Plan, "plan", "Show the current plan", None),
    (
        BuiltIn::Context,
        "context",
        "Show the entries of the context store",
        None,
    ),
    (
        BuiltIn::Status,
        "status",
        "Show the workspace, mode, model and size of the conversation",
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

/// Whether a skill of this name is a command: every built-in name, those of the terminal
/// included, wins over a skill's, so a name means the same everywhere.
fn is_skill_command(name: &str) -> bool {
    is_command_name(name)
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
                &skill.description,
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
    /// The model gets `parts` in its place.
    Skill {
        name: String,
        parts: Vec<ContentPart>,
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

/// What `/undo` did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Undone {
    pub text: String,
    /// The turn is undone, so the conversation goes back to before it too.
    pub undone: bool,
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
    /// The plan as Markdown; `None` without one.
    fn plan(&self) -> Option<String> {
        None
    }
    /// Puts the files back as they were before the latest turn. The checkpoints are the
    /// implementer's.
    fn undo(&self) -> Undone {
        Undone {
            text: "Nothing to undo: no checkpoint of the files is kept here.".into(),
            undone: false,
        }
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

/// An agent without skills, a context store or checkpoints.
pub struct NoWorkspace;

impl WorkspaceCommands for NoWorkspace {}

/// What `/status` shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub workspace: Option<String>,
    pub mode: String,
    pub model: Option<String>,
    /// The messages of the conversation, without the system prompt.
    pub messages: usize,
    pub running_jobs: usize,
}

/// The conversation the commands act on.
#[async_trait]
pub trait CommandHost: Send {
    fn workspace(&self) -> &dyn WorkspaceCommands;
    fn status(&self) -> Status;
    fn plan(&self) -> Option<String> {
        self.workspace().plan()
    }
    /// `/undo`: the files through [`WorkspaceCommands::undo`], and the conversation with them.
    fn undo(&mut self) -> Undone;
    /// `Err`: why not; the conversation is as it was.
    async fn compact(&mut self, instructions: Option<String>) -> Result<CompactReport, String>;
}

/// What a command comes to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandOutcome {
    /// It is done; this is what it says. The model sees none of it.
    Said(String),
    /// A turn starts with this prompt.
    Prompt(String),
}

/// Runs a command.
pub async fn run(call: CommandCall, host: &mut dyn CommandHost) -> CommandOutcome {
    let command = match call.command {
        Command::Skill(name) => {
            return CommandOutcome::Prompt(host.workspace().skill_prompt(&name, &call.arguments))
        }
        Command::BuiltIn(command) => command,
    };
    if command.entry().3.is_none() && !call.arguments.is_empty() {
        return CommandOutcome::Said(command.usage());
    }
    CommandOutcome::Said(match command {
        BuiltIn::Undo => host.undo().text,
        BuiltIn::Compact => {
            let instructions = Some(call.arguments).filter(|text| !text.is_empty());
            match host.compact(instructions).await {
                Ok(report) => compact_text(&report),
                Err(error) => {
                    format!("Not compacted, the conversation is as it was: {error}")
                }
            }
        }
        BuiltIn::Plan => host
            .plan()
            .filter(|plan| !plan.is_empty())
            .unwrap_or_else(|| "No plan yet.".into()),
        BuiltIn::Context => context_text(&host.workspace().context()),
        BuiltIn::Status => status_text(&host.status()),
        BuiltIn::Skills => skills_text(&host.workspace().skills()),
    })
}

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

fn skills_text(skills: &[SkillInfo]) -> String {
    if skills.is_empty() {
        return "No workspace skills found.".into();
    }
    let lines: Vec<String> = skills
        .iter()
        .map(|skill| format!("{}: {}", skill.name, skill.description))
        .collect();
    lines.join("\n")
}

fn status_text(status: &Status) -> String {
    let mut lines = Vec::new();
    if let Some(workspace) = &status.workspace {
        lines.push(format!("Workspace: {workspace}"));
    }
    lines.push(format!("Mode: {}", status.mode));
    if let Some(model) = &status.model {
        lines.push(format!("Model: {model}"));
    }
    lines.push(format!("Messages: {}", status.messages));
    lines.push(format!("Background jobs: {}", status.running_jobs));
    lines.join("\n")
}

/// The commands of a session, for the turn that runs one: it holds the session's turn slot.
struct SessionCommands<'a> {
    session: &'a Arc<Session>,
    workspace: Arc<dyn WorkspaceCommands>,
    cancel: &'a CancellationToken,
}

impl Session {
    /// What the commands of this session work with; `None`: its messages are text only.
    pub(super) fn workspace_commands(&self) -> Option<Arc<dyn WorkspaceCommands>> {
        let context = {
            let state = self.state.lock();
            state.options.commands.then(|| self.context_of(&state))?
        };
        Some(self.factory().workspace(&context))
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
                Asked::Skill {
                    parts: prompt.chain(others).collect(),
                    name,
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
        let context = self.context_of(&self.state.lock());
        let mut host = SessionCommands {
            session: self,
            workspace: self.factory().workspace(&context),
            cancel,
        };
        let command = Command::BuiltIn(command);
        match run(CommandCall { command, arguments }, &mut host).await {
            CommandOutcome::Said(text) | CommandOutcome::Prompt(text) => text,
        }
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

#[async_trait]
impl CommandHost for SessionCommands<'_> {
    fn workspace(&self) -> &dyn WorkspaceCommands {
        &*self.workspace
    }

    fn status(&self) -> Status {
        let option = |key: &str| {
            let options = self.session.config();
            let option = options.into_iter().find(|option| option.key == key)?;
            option.value.as_str().map(str::to_string)
        };
        Status {
            workspace: self.session.cwd(),
            mode: self.session.mode().as_str().to_string(),
            model: option("model").filter(|model| !model.is_empty()),
            messages: self
                .session
                .history()
                .iter()
                .filter(|message| message["role"] != "system")
                .count(),
            running_jobs: self
                .session
                .jobs()
                .iter()
                .filter(|job| job.state != "exited")
                .count(),
        }
    }

    /// The plan the user decides on, and the agent's own list of steps.
    fn plan(&self) -> Option<String> {
        let presented = self.session.state.lock().plan.clone().map(|plan| {
            let state = plan.state.as_str().replace('_', " ");
            format!("Plan {} ({state}):\n\n{}", plan.revision, plan.text)
        });
        let steps = self.session.last_payload(kind::PLAN);
        let steps = steps.as_ref().map(checklist);
        let plans: Vec<String> = presented.into_iter().chain(steps).collect();
        Some(plans.join("\n\n"))
    }

    /// The files only: a session keeps no conversation from before a turn yet.
    fn undo(&mut self) -> Undone {
        self.workspace.undo()
    }

    async fn compact(&mut self, instructions: Option<String>) -> Result<CompactReport, String> {
        self.session
            .compact_in_turn(instructions, self.cancel)
            .await
            .map_err(|error| error.message)?
            .report
    }
}

#[cfg(test)]
#[path = "commands_tests.rs"]
pub(crate) mod tests;
