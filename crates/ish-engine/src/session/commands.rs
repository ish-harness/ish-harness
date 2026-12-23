//! The slash commands: what they are, how one is told from ordinary text, and what each does.
//!
//! The terminal session of `ish code` and a session's client run the same commands. Each side is a
//! [`CommandHost`]: it knows its conversation (what `/compact`, `/status` and `/undo` act on) and
//! the [`WorkspaceCommands`] of its agent. The commands, their bodies and what they say are here
//! once. A command never reaches the model as text; only a skill's does, as the prompt [`run`]
//! returns for it.

use super::compact::NOTHING_TO_COMPACT;
use super::title::{one_line, shortened};
use super::Session;
use crate::CompactReport;
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;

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
    fn skills(&self) -> Vec<SkillInfo>;
    /// The entries of the context store.
    fn context(&self) -> Vec<(String, Value)>;
    /// The plan as Markdown; `None` without one.
    fn plan(&self) -> Option<String>;
    /// Puts the files back as they were before the latest turn. The checkpoints are the
    /// implementer's.
    fn undo(&self) -> Undone;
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
            .workspace()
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

/// The commands of a stored session.
pub struct SessionCommands {
    session: Arc<Session>,
    workspace: Arc<dyn WorkspaceCommands>,
}

impl SessionCommands {
    pub fn new(session: Arc<Session>, workspace: Arc<dyn WorkspaceCommands>) -> Self {
        Self { session, workspace }
    }
}

#[async_trait]
impl CommandHost for SessionCommands {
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
            model: option("model"),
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

    /// The files only: a session keeps no conversation from before a turn yet.
    fn undo(&mut self) -> Undone {
        if self.session.turn_running() {
            return Undone {
                text: "A turn is running; undo it once it has ended.".into(),
                undone: false,
            };
        }
        self.workspace.undo()
    }

    async fn compact(&mut self, instructions: Option<String>) -> Result<CompactReport, String> {
        match self.session.compact_now(instructions.as_deref()).await {
            Ok(done) => (done.report).ok_or_else(|| "the compaction was cancelled".into()),
            Err(error) if error.details["reason"] == NOTHING_TO_COMPACT => Ok(Default::default()),
            Err(error) => Err(error.message),
        }
    }
}

#[cfg(test)]
#[path = "commands_tests.rs"]
mod tests;
