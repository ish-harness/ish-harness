//! Permission rules: what a user, a project or an answer said about commands, edits, tools and MCP servers.
//!
//! In JSON, in every place a rule is written (settings files, the store, a request):
//!
//! ```json
//! {"kind": "command_prefix", "words": ["cargo", "test"], "effect": "allow"}
//! {"kind": "command_exact", "command": "make deploy", "folder": "/work/app", "effect": "reject"}
//! {"kind": "edit", "path": "src", "effect": "allow"}
//! {"kind": "tool", "tool": "fetch_page", "effect": "ask"}
//! {"kind": "server", "server": "docs", "tool": "search", "effect": "allow"}
//! ```
//!
//! An edit rule that asks or rejects is about `delete` too; one that allows is not.
//!
//! Command and edit rules are about ish's own `bash`, `write` and `edit` only, not about an app's tool of that name.
//! An allowing rule is read narrowly, an asking or rejecting one widely: when it cannot be told whether it applies, a
//! person is asked. No rule holds a secret. What the rules together mean for a call is in [`super::decide`].

mod wire;

use crate::request_members::unknown_option;
use crate::settings::file::looks_like_a_credential;
use ish_caps::command_rule::{self, shown, CommandRule, CommandScope, Match};
use ish_caps::workspace::{FolderSet, Located, Removal};
use ish_data_plane::events::ToolKind;
use serde_json::{json, Map, Value};
use std::path::{Component, Path, PathBuf};

const MAX_TEXT_CHARS: usize = 4_096;
const MAX_WORDS: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    Allow,
    /// A person answers each time, in `auto` too.
    Ask,
    Reject,
}

/// Where a rule comes from.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RuleSource {
    /// The user's settings file.
    User,
    /// The settings file of the project in this folder.
    Project(PathBuf),
    /// The user's answer, for the session.
    Session,
    /// The user's answer, kept for the project in this folder.
    Folder(PathBuf),
}

impl RuleSource {
    /// The folder the rule is about; `None`: every folder of the session.
    fn folder(&self) -> Option<&Path> {
        match self {
            RuleSource::User | RuleSource::Session => None,
            RuleSource::Project(folder) | RuleSource::Folder(folder) => Some(folder),
        }
    }
}

/// What a rule is about.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Subject {
    Command(CommandRule),
    /// The `write` and `edit` tools in `path`, a file or a folder with all in it. `folder`: where a relative path
    /// starts; `None`: in the rule's own folder, or in each folder of the session.
    Edit {
        folder: Option<PathBuf>,
        path: String,
    },
    /// One of ish's tools by its name.
    Tool(String),
    /// A function of the application by its name: it may have the name of one of ish's tools, and is another tool.
    AppTool(String),
    /// A tool of an MCP server, or all of them. `identity`: the very server ([`McpCall::identity`]).
    Server {
        server: String,
        tool: Option<String>,
        identity: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Rule {
    pub effect: Effect,
    pub subject: Subject,
    pub source: RuleSource,
    /// The command also runs without the operating system's sandbox. Only a session's rule has it, and only for
    /// commands run from the one folder it names.
    pub unconfined: bool,
    /// The id it is stored under; `None`: it was not stored.
    pub stored_id: Option<String>,
}

/// A string member without characters a person could not see. No error quotes it.
fn text(map: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    let Some(value) = map.get(key) else {
        return Ok(None);
    };
    let text = value
        .as_str()
        .ok_or_else(|| format!("`{key}` must be a text"))?;
    if text.trim().is_empty() {
        return Err(format!("`{key}` is empty"));
    }
    // An exact command may be longer and may hold a line break; `describe` writes it out.
    if key != "command" {
        if text.chars().count() > MAX_TEXT_CHARS {
            return Err(format!("`{key}` is too long"));
        }
        if text.chars().any(command_rule::hidden) {
            return Err(format!("`{key}` holds a hidden or control character"));
        }
    }
    if looks_like_a_credential(text) {
        return Err(format!(
            "`{key}` looks like it holds a credential; no rule does"
        ));
    }
    Ok(Some(text.to_string()))
}

impl Rule {
    /// Reads a rule. `Err`: what is wrong, without a place and without quoting a value.
    pub fn from_json(value: &Value, source: RuleSource) -> Result<Self, String> {
        let map = value.as_object().ok_or(
            "a rule is an object, such as {\"kind\": \"tool\", \"tool\": \"fetch_page\", \"effect\": \"ask\"}",
        )?;
        let kind = text(map, "kind")?.ok_or("a rule has a `kind`")?;
        let mut known =
            match kind.as_str() {
                "command_prefix" => vec!["words", "folder", "unconfined"],
                "command_exact" => vec!["command", "folder", "unconfined"],
                "edit" => vec!["path", "folder"],
                "tool" | "app_tool" => vec!["tool"],
                "server" => vec!["server", "tool", "identity"],
                _ => return Err(
                    "`kind` must be command_prefix, command_exact, edit, tool, app_tool or server"
                        .into(),
                ),
            };
        // A project's rules hold in its folder, and only an answer knows the very server or ends the confinement.
        match source {
            RuleSource::Project(_) => {
                known.retain(|key| !matches!(*key, "folder" | "unconfined" | "identity"));
            }
            RuleSource::User => known.retain(|key| !matches!(*key, "unconfined" | "identity")),
            RuleSource::Folder(_) => known.retain(|key| *key != "unconfined"),
            RuleSource::Session => {}
        }
        known.extend(["kind", "effect"]);
        if let Some(unknown) = map.keys().find(|key| !known.contains(&key.as_str())) {
            // a session's rules are a request; a settings file keeps the words of a file
            return Err(match source {
                RuleSource::Session => unknown_option(unknown, &known),
                _ => format!("unknown key; a rule of this kind has {}", known.join(", ")),
            });
        }
        let effect = match map.get("effect").and_then(Value::as_str) {
            Some("allow") => Effect::Allow,
            Some("ask") => Effect::Ask,
            Some("reject") => Effect::Reject,
            _ => return Err("`effect` must be allow, ask or reject".into()),
        };
        let unconfined = match map.get("unconfined") {
            None => false,
            Some(value) => value
                .as_bool()
                .ok_or("`unconfined` must be true or false")?,
        };
        let folder = match text(map, "folder")?.map(PathBuf::from) {
            Some(folder) if !folder.is_absolute() => {
                return Err("`folder` must be an absolute path".into())
            }
            Some(folder) if source.folder().is_some_and(|own| !folder.starts_with(own)) => {
                return Err("`folder` lies outside the rule's own folder".into())
            }
            found => found,
        };
        if unconfined && folder.is_none() {
            return Err("a rule with `unconfined` names its `folder`".into());
        }
        let subject = match kind.as_str() {
            "edit" => {
                let path = text(map, "path")?.unwrap_or_else(|| ".".into());
                if path.contains(['*', '?']) || path.starts_with('~') {
                    return Err(
                        "`path` names a file or a folder (with all in it), not a pattern or `~`"
                            .into(),
                    );
                }
                let leaves = Path::new(&path)
                    .components()
                    .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir));
                if effect == Effect::Allow && leaves && source.folder().is_some() {
                    return Err("`path` of an allowing rule of a project stays in it".into());
                }
                Subject::Edit { folder, path }
            }
            "tool" => {
                let tool = text(map, "tool")?.ok_or("the rule lacks `tool`")?;
                if tool.starts_with("mcp__") {
                    return Err("name an MCP tool with the kind `server`".into());
                }
                let own = ["bash", "write", "edit"]
                    .iter()
                    .any(|own| tool.eq_ignore_ascii_case(own));
                if own && effect == Effect::Allow {
                    return Err(
                        "allow `bash`, `write` and `edit` with command and edit rules".into(),
                    );
                }
                Subject::Tool(tool)
            }
            "app_tool" => Subject::AppTool(text(map, "tool")?.ok_or("the rule lacks `tool`")?),
            "server" => Subject::Server {
                server: text(map, "server")?.ok_or("the rule lacks `server`")?,
                tool: text(map, "tool")?,
                identity: text(map, "identity")?,
            },
            _ => {
                // A project's commands were written for its folder.
                let bound = match &source {
                    RuleSource::Project(own) => Some(own.clone()),
                    _ => folder,
                };
                let rule = if kind == "command_exact" {
                    let command = text(map, "command")?.ok_or("the rule lacks `command`")?;
                    CommandRule::exact(command, bound)?
                } else {
                    let words = words(map)?;
                    let free = CommandRule::prefix(words.clone(), None)?;
                    // Only a prefix that names a relative path is held to one folder.
                    if matches!(source, RuleSource::Project(_)) && free.allow_refusal().is_none() {
                        free
                    } else {
                        CommandRule::prefix(words, bound)?
                    }
                };
                if effect == Effect::Allow {
                    if let Some(refusal) = rule.allow_refusal() {
                        return Err(format!("the command cannot be allowed: {refusal}"));
                    }
                }
                Subject::Command(rule)
            }
        };
        Ok(Self {
            effect,
            subject,
            source,
            unconfined,
            stored_id: None,
        })
    }

    /// The JSON [`Self::from_json`] reads.
    pub fn to_json(&self) -> Value {
        let mut value = match &self.subject {
            Subject::Command(rule) => match rule.words() {
                Some(words) => json!({"kind": "command_prefix", "words": words}),
                None => json!({"kind": "command_exact", "command": rule.command()}),
            },
            Subject::Edit { path, .. } => json!({"kind": "edit", "path": path}),
            Subject::Tool(tool) => json!({"kind": "tool", "tool": tool}),
            Subject::AppTool(tool) => json!({"kind": "app_tool", "tool": tool}),
            Subject::Server {
                server,
                tool,
                identity,
            } => {
                let mut value = json!({"kind": "server", "server": server});
                for (key, found) in [("tool", tool), ("identity", identity)] {
                    if let Some(found) = found {
                        value[key] = json!(found);
                    }
                }
                value
            }
        };
        let folder = match &self.subject {
            Subject::Command(rule) => rule.folder(),
            Subject::Edit { folder, .. } => folder.as_deref(),
            _ => None,
        };
        if let (Some(folder), false) = (folder, matches!(self.source, RuleSource::Project(_))) {
            value["folder"] = json!(folder.to_string_lossy());
        }
        if self.unconfined {
            value["unconfined"] = json!(true);
        }
        value["effect"] = json!(self.effect);
        value
    }

    /// Names the rule in lists and events: the same rule from the same place has the same id.
    pub fn id(&self) -> String {
        if let Some(id) = &self.stored_id {
            return id.clone();
        }
        let source = match &self.source {
            RuleSource::User => json!("user"),
            RuleSource::Session => json!("session"),
            RuleSource::Project(folder) => json!(["project", folder.to_string_lossy()]),
            RuleSource::Folder(folder) => json!(["folder", folder.to_string_lossy()]),
        };
        let what = json!([source, self.to_json()]).to_string();
        crate::crypto::hash_sha256(what.as_bytes())[..16].to_string()
    }

    /// The rule for a person, as in a list of rules: "Allow commands that start with `cargo test`".
    pub fn describe(&self) -> String {
        let effect = match self.effect {
            Effect::Allow => "Allow",
            Effect::Ask => "Ask about",
            Effect::Reject => "Reject",
        };
        let more = if self.unconfined {
            ", also outside the sandbox"
        } else {
            ""
        };
        format!("{effect} {}{more}", self.subject.describe())
    }
}

fn words(map: &Map<String, Value>) -> Result<Vec<String>, String> {
    let list = map
        .get("words")
        .and_then(Value::as_array)
        .filter(|list| (1..=MAX_WORDS).contains(&list.len()))
        .ok_or("`words` must be a list with the program and the words after it")?;
    let words: Vec<String> = list
        .iter()
        .map(|word| word.as_str().map(str::to_string))
        .collect::<Option<_>>()
        .ok_or("`words` must hold texts only")?;
    let whole = words.join(" ");
    if whole.chars().count() > MAX_TEXT_CHARS {
        return Err("`words` is too long".into());
    }
    if looks_like_a_credential(&whole) {
        return Err("`words` looks like it holds a credential; no rule does".into());
    }
    Ok(words)
}

impl Subject {
    pub(crate) fn describe(&self) -> String {
        match self {
            Subject::Command(rule) => rule.describe(),
            Subject::Edit { folder, path } => {
                let what = if path == "." {
                    "edits of files".to_string()
                } else {
                    format!("edits of `{path}`")
                };
                match folder {
                    Some(folder) => format!("{what} in {}", shown(&folder.to_string_lossy())),
                    None => what,
                }
            }
            Subject::Tool(name) => format!("the tool `{}`", shown(name)),
            Subject::AppTool(name) => format!("the app's tool `{}`", shown(name)),
            Subject::Server {
                server,
                tool: Some(tool),
                ..
            } => format!(
                "the tool `{}` of the MCP server `{}`",
                shown(tool),
                shown(server)
            ),
            Subject::Server { server, .. } => {
                format!("every tool of the MCP server `{}`", shown(server))
            }
        }
    }
}

/// Where an MCP server of the session comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerOrigin {
    /// A flag, or the program ish is part of.
    Host,
    User,
    /// The client named it.
    Client,
    Project(PathBuf),
}

/// The MCP tool behind a call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpCall {
    pub server: String,
    /// The tool's own name at the server.
    pub tool: String,
    pub origin: ServerOrigin,
    /// The server's name and a hash of what makes it this server ([`crate::session::mcp::rule_server`]): another
    /// server under the same name is asked about anew.
    pub identity: String,
    /// The server's own word (`readOnlyHint`).
    pub read_only_hint: bool,
}

/// Whose tool is called.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolOwner {
    /// One of ish's own tools.
    Ish,
    /// A tool of the program ish is part of, with its own declaration.
    App {
        read_only: bool,
    },
    Mcp(McpCall),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    Command {
        command: String,
        cwd: Option<String>,
    },
    /// The file a `write` or an `edit` changes.
    Change(String),
    /// The file or folder a `delete` removes, with all in it.
    Remove(String),
    /// The file or folder another tool of ish looks at.
    Path(String),
    Other,
    /// One of ish's tools with arguments it will refuse, or that are not understood.
    Unclear,
}

/// One tool call as the rules see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    pub(crate) tool: String,
    pub(crate) target: Target,
    pub(crate) owner: ToolOwner,
    /// It asks to run without the operating system's sandbox.
    pub(crate) unconfined: bool,
    /// A secret was found in it.
    pub(crate) secret: bool,
    /// What the session's gate takes the tool for, where that says more than its name and owner do.
    pub(crate) changes_nothing: Option<bool>,
}

impl Call {
    /// The call's tool as a rule names it.
    fn by_name(&self) -> Subject {
        match self.owner {
            ToolOwner::App { .. } => Subject::AppTool(self.tool.clone()),
            _ => Subject::Tool(self.tool.clone()),
        }
    }

    fn named_by(&self, subject: &Subject) -> bool {
        match (subject, &self.owner) {
            (Subject::Tool(name), ToolOwner::Ish)
            | (Subject::AppTool(name), ToolOwner::App { .. }) => *name == self.tool,
            _ => false,
        }
    }

    /// `arguments` are the call's under the names the tool declares
    /// (`ish_data_plane::tool_arguments::own_tool_arguments`), so that the rules judge what the tool runs. `secret`:
    /// the session's masker found a secret in them.
    pub fn new(tool: &str, arguments: &Value, owner: ToolOwner, secret: bool) -> Self {
        use ish_caps::coding_tools::{
            argument_path, argument_pattern, mutating_call, MutatingCall,
        };
        let ish = owner == ToolOwner::Ish;
        // ish finds its own tools in any letter case.
        let name = if ish {
            tool.to_ascii_lowercase()
        } else {
            tool.to_string()
        };
        let path_or = |missing: Target| argument_path(arguments).map_or(missing, Target::Path);
        let target = match name.as_str() {
            _ if !ish => Target::Other,
            "bash" | "write" | "edit" => match mutating_call(&name, arguments) {
                Ok(MutatingCall::Bash { command, cwd }) => Target::Command {
                    command,
                    cwd: cwd.filter(|cwd| !cwd.trim().is_empty()),
                },
                Ok(MutatingCall::Write { path, .. } | MutatingCall::Edit { path, .. }) => {
                    Target::Change(path)
                }
                Err(_) => Target::Unclear,
            },
            "read" => path_or(Target::Unclear),
            "delete" => argument_path(arguments).map_or(Target::Unclear, Target::Remove),
            "grep" | "ls" => path_or(Target::Path(".".into())),
            "glob" => {
                let path = argument_path(arguments).unwrap_or_else(|| ".".into());
                let pattern = argument_pattern(arguments).unwrap_or_default();
                let split = ish_data_plane::permissions::split_glob(&pattern);
                Target::Path(split.judged(&path))
            }
            _ => Target::Other,
        };
        let unconfined = ish
            && name == "bash"
            && !matches!(
                arguments.get("unconfined"),
                None | Some(Value::Null | Value::Bool(false))
            );
        let secret = secret || {
            let text = match &target {
                Target::Command { command, .. } => command.clone(),
                Target::Change(_) => arguments.to_string(),
                _ => String::new(),
            };
            looks_like_a_credential(&text)
        };
        Self {
            tool: name,
            target,
            owner,
            unconfined,
            secret,
            changes_nothing: None,
        }
    }

    pub(crate) fn taken_for(mut self, read_only: bool) -> Self {
        self.changes_nothing = Some(read_only);
        self
    }

    /// Whether the call changes nothing: one of ish's tools by its kind, an app's by its own word and never by its
    /// name, an MCP tool by its server's word only when the user or the host chose the server.
    pub fn read_only(&self) -> bool {
        if let Some(read_only) = self.changes_nothing {
            return read_only;
        }
        match &self.owner {
            ToolOwner::Ish => ToolKind::of_tool(&self.tool).is_read_only(),
            ToolOwner::App { read_only } => *read_only,
            ToolOwner::Mcp(call) => {
                call.read_only_hint
                    && matches!(call.origin, ServerOrigin::Host | ServerOrigin::User)
            }
        }
    }
}

/// The session a call is made in.
#[derive(Clone, Copy, Debug)]
pub struct Place<'a> {
    pub folders: &'a FolderSet,
    /// The shell `bash` runs with.
    pub shell: &'a Path,
    /// The files hooks and MCP servers are started from ([`crate::settings::resolve::Effective::programs`]).
    pub programs: &'a [PathBuf],
    /// The value of `PATH` that `bash` runs with ([`ish_caps::shell::shell_environment`]).
    pub path: &'a str,
}

impl<'a> Place<'a> {
    fn scope(&self, cwd: &'a Path) -> CommandScope<'a> {
        CommandScope {
            folders: self.folders,
            cwd,
            shell: self.shell,
            programs: self.programs,
            path: self.path,
        }
    }
}

impl Place<'_> {
    /// Whether the call writes or removes what git, ish, a hook or an MCP server runs, or decides what they run: no
    /// rule stands for such a call, nor for a removal that could not be looked through.
    pub(crate) fn touches(&self, call: &Call) -> Removal {
        match &call.target {
            Target::Change(_)
                if self
                    .change(call)
                    .is_some_and(|located| located.runs_later(self.programs)) =>
            {
                Removal::RunsLater
            }
            Target::Remove(path) => {
                let base = self.folders.cwd().path();
                self.folders.removal(base, path, self.programs)
            }
            _ => Removal::Harmless,
        }
    }

    pub(crate) fn change(&self, call: &Call) -> Option<Located<'_>> {
        match &call.target {
            Target::Change(path) => self.folders.locate(path).ok(),
            _ => None,
        }
    }
}

/// Where a command call runs.
struct Runs {
    /// The folder the call starts in.
    start: PathBuf,
    /// The session's folder that one is in: exact rules are about the text from there.
    start_owner: PathBuf,
    /// The folder the commands run in, after a leading `cd`.
    at: PathBuf,
    /// The session's folder that one is in.
    owner: PathBuf,
}

impl Runs {
    /// Whether a rule kept for a project holds here.
    fn within(&self, source: &RuleSource, command: &CommandRule) -> bool {
        let here = if command.words().is_some() {
            &self.owner
        } else {
            &self.start_owner
        };
        source.folder().is_none_or(|folder| folder == here)
    }
}

fn command_place(command: &str, cwd: Option<&str>, place: &Place<'_>) -> Option<Runs> {
    let located = place.folders.locate(cwd.unwrap_or(".")).ok()?;
    let start_owner = located.folder.path().to_path_buf();
    let start = located.path;
    let at = command_rule::runs_in(command, &place.scope(&start));
    let owner = place.folders.locate_from(&at, ".").ok()?;
    let owner = owner.folder.path().to_path_buf();
    Some(Runs {
        start,
        start_owner,
        at,
        owner,
    })
}

/// Whether an asking or rejecting rule for a server or for a tool by its name is about the call: that needs no folder.
/// `None`: the rule is about commands or files.
pub(crate) fn restricts_by_name(rule: &Rule, call: &Call) -> Option<Match> {
    let when = |yes: bool| if yes { Match::Yes } else { Match::No };
    Some(match (&rule.subject, &call.owner) {
        (
            Subject::Server {
                server,
                tool,
                identity,
            },
            ToolOwner::Mcp(mcp),
        ) => when(
            mcp.server == *server
                && tool.as_ref().is_none_or(|tool| *tool == mcp.tool)
                && identity.as_ref().is_none_or(|known| *known == mcp.identity),
        ),
        (Subject::Server { .. }, _) => Match::No,
        (Subject::Tool(name), ToolOwner::Ish) | (Subject::AppTool(name), ToolOwner::App { .. }) => {
            when(call.tool.eq_ignore_ascii_case(name))
        }
        (Subject::Tool(_) | Subject::AppTool(_), _) => Match::No,
        (Subject::Command(_) | Subject::Edit { .. }, _) => return None,
    })
}

/// What an asking or rejecting rule's path stands for: itself, and elsewhere than on Windows, where `\` is a
/// character of a name, also the `/` form of one written with it (on Windows, say), so that the rule does not lose
/// its effect. An allowing rule holds for the name only.
fn restricted_paths(path: &str, windows: bool) -> Vec<String> {
    let mut readings = vec![path.to_string()];
    if !windows && path.contains('\\') {
        readings.push(path.replace('\\', "/"));
    }
    readings
}

/// Whether `target`, a full path of Windows on any drive, is what `path` names: a path of an asking or rejecting
/// rule written from the root with no drive, which is about every drive (resolved from the session's folders it
/// would only be about theirs). `removes`: what is removed takes all in it along.
fn on_any_drive(target: &str, path: &str, removes: bool) -> bool {
    fn names(path: &str) -> Vec<String> {
        path.split('/')
            .filter(|name| !matches!(*name, "" | "."))
            .map(str::to_lowercase)
            .collect()
    }
    let (target, path) = (target.replace('\\', "/"), path.replace('\\', "/"));
    let target = target.strip_prefix("//?/").unwrap_or(&target);
    let drive = target
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphabetic);
    let Some(rest) = target.get(2..).filter(|_| drive && &target[1..2] == ":") else {
        return false;
    };
    if !path.starts_with('/') || path.starts_with("//") {
        return false;
    }
    let (target, wanted) = (names(rest), names(&path));
    target.starts_with(&wanted) || removes && wanted.starts_with(&target)
}

/// Whether an asking or rejecting rule is about the call, in whatever folder it is made.
pub(crate) fn restricts(rule: &Rule, call: &Call, place: &Place<'_>) -> Match {
    if let Some(found) = restricts_by_name(rule, call) {
        return found;
    }
    match (&rule.subject, &call.owner) {
        (Subject::Server { .. } | Subject::Tool(_) | Subject::AppTool(_), _)
        | (_, ToolOwner::Mcp(_)) => Match::No,
        (Subject::Command(wanted), _) => match &call.target {
            Target::Command { command, .. } => {
                command_rule::restricts(wanted, command, place.shell)
            }
            Target::Unclear if call.tool == "bash" => Match::Unknown,
            _ => Match::No,
        },
        (Subject::Edit { folder, path }, _) => {
            let folders = place.folders;
            let (targets, removes) = match &call.target {
                Target::Change(target) => {
                    let target = folders.resolve(folders.cwd().path(), target);
                    (target.map(|target| vec![target]), false)
                }
                Target::Remove(target) => (folders.removed(folders.cwd().path(), target), true),
                Target::Unclear if call.tool != "bash" => return Match::Unknown,
                _ => return Match::No,
            };
            let Ok(targets) = targets else {
                return Match::Unknown;
            };
            // What is removed takes all in it along.
            let about = |wanted: &Path| {
                targets
                    .iter()
                    .any(|target| under(target, wanted) || removes && under(wanted, target))
            };
            let bases: Vec<&Path> = match folder.as_deref().or(rule.source.folder()) {
                Some(folder) => vec![folder],
                None => place.folders.iter().map(|folder| folder.path()).collect(),
            };
            // A folder written with `\` is read both ways too, where the other one is a folder's full path.
            let bases = bases.into_iter().flat_map(|base| {
                restricted_paths(&base.to_string_lossy(), cfg!(windows))
                    .into_iter()
                    .skip(1)
                    .map(PathBuf::from)
                    .filter(|other| other.is_absolute())
                    .chain([base.to_path_buf()])
            });
            let paths = restricted_paths(path, cfg!(windows));
            let elsewhere =
                |target: &PathBuf| on_any_drive(&target.to_string_lossy(), path, removes);
            if cfg!(windows) && targets.iter().any(elsewhere) {
                return Match::Yes;
            }
            let mut found = Match::No;
            for (base, path) in bases.flat_map(|base| paths.iter().map(move |p| (base.clone(), p)))
            {
                match place.folders.resolve(&base, path) {
                    Ok(wanted) if about(&wanted) => return Match::Yes,
                    Ok(_) => {}
                    Err(_) => found = Match::Unknown,
                }
            }
            found
        }
    }
}

/// Whether `path` is `folder` or in it. Letter case is ignored where the file systems ignore it: this is asked for
/// restrictions only.
pub(super) fn under(path: &Path, folder: &Path) -> bool {
    under_on(path, folder, cfg!(any(windows, target_os = "macos")))
}

fn under_on(path: &Path, folder: &Path, ignores_case: bool) -> bool {
    if ignores_case {
        let lower = |path: &Path| PathBuf::from(path.to_string_lossy().to_lowercase());
        return lower(path).starts_with(lower(folder));
    }
    path.starts_with(folder)
}

/// Whether a rule of `source` for a tool holds for this call: a project's holds for what lies in its folder, and for a
/// call about no path only in the working folder's project.
fn tool_rule_holds(source: &RuleSource, call: &Call, place: &Place<'_>) -> bool {
    let Some(own) = source.folder() else {
        return true;
    };
    match &call.target {
        Target::Path(path) | Target::Remove(path) => place
            .folders
            .locate(path)
            .is_ok_and(|located| located.folder.path() == own),
        _ => own == place.folders.cwd().path(),
    }
}

/// The ids of the rules that allow the call; `None`: they do not. `unconfined`: only rules that also allow a command
/// to run without the sandbox count.
pub(crate) fn allowed_by(
    rules: &[Rule],
    call: &Call,
    place: &Place<'_>,
    unconfined: bool,
) -> Option<Vec<String>> {
    let mut allowing = rules.iter().filter(|rule| {
        let held = matches!(&rule.subject, Subject::Command(command) if command.folder().is_some());
        let ends_confinement = rule.unconfined && held && rule.source == RuleSource::Session;
        rule.effect == Effect::Allow && (!unconfined || ends_confinement)
    });
    if let ToolOwner::Mcp(mcp) = &call.owner {
        return allowing
            .find(|rule| match &rule.subject {
                Subject::Server {
                    server,
                    tool,
                    identity,
                } => {
                    let own_project = match (&rule.source, &mcp.origin) {
                        (RuleSource::Folder(a), ServerOrigin::Project(b)) => a == b,
                        _ => false,
                    };
                    let same = match (identity, &rule.source, &mcp.origin) {
                        // The answer kept for an extra folder is about that project's own servers.
                        (Some(known), source, _) => {
                            *known == mcp.identity
                                && (own_project || tool_rule_holds(source, call, place))
                        }
                        // A file allows the tools of the servers it names itself: another server under that name is
                        // not the one its writer meant.
                        (None, RuleSource::User, ServerOrigin::User | ServerOrigin::Host) => true,
                        (None, RuleSource::Project(a), ServerOrigin::Project(b)) => a == b,
                        _ => false,
                    };
                    same && *server == mcp.server && tool.as_ref().is_none_or(|t| *t == mcp.tool)
                }
                _ => false,
            })
            .map(|rule| vec![rule.id()]);
    }
    if place.touches(call) != Removal::Harmless {
        return None;
    }
    match &call.target {
        Target::Unclear => None,
        Target::Other | Target::Path(_) | Target::Remove(_) => allowing
            .find(|rule| call.named_by(&rule.subject) && tool_rule_holds(&rule.source, call, place))
            .map(|rule| vec![rule.id()]),
        Target::Command { command, cwd } => {
            let runs = command_place(command, cwd.as_deref(), place)?;
            let (rules, known): (Vec<&Rule>, Vec<&CommandRule>) = allowing
                .filter_map(|rule| match &rule.subject {
                    Subject::Command(command) if runs.within(&rule.source, command) => {
                        Some((rule, command))
                    }
                    _ => None,
                })
                .unzip();
            let scope = place.scope(&runs.start);
            let used = command_rule::covered(command, &known, &scope).ok()?;
            Some(used.into_iter().map(|at| rules[at].id()).collect())
        }
        Target::Change(_) => {
            let located = place.change(call)?;
            allowing
                .find(|rule| {
                    let Subject::Edit { folder, path } = &rule.subject else {
                        return false;
                    };
                    let base = folder
                        .as_deref()
                        .or(rule.source.folder())
                        .unwrap_or(located.folder.path());
                    // A folder of the session inside another one has its own rules.
                    place.folders.locate_from(base, path).is_ok_and(|wanted| {
                        wanted.folder.path() == located.folder.path()
                            && located.path.starts_with(&wanted.path)
                    })
                })
                .map(|rule| vec![rule.id()])
        }
    }
}

/// What an "always" answer to a call stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Offer {
    pub subjects: Vec<Subject>,
    /// The session's folder a rule for the project is kept for.
    pub folder: PathBuf,
    /// The folder the commands run in: what is allowed outside the sandbox is allowed there only.
    pub at: Option<PathBuf>,
}

/// The rules an "always" answer to this call would add; `None` when no rule can stand for it.
pub(crate) fn offer(rules: &[Rule], call: &Call, place: &Place<'_>) -> Option<Offer> {
    if call.secret || place.touches(call) != Removal::Harmless {
        return None;
    }
    // No answer is kept for an app's function under the name of a built-in tool that runs, writes or removes: it would
    // read as one about that tool.
    let built_in = ["bash", "write", "edit", "delete", "eval_code"];
    if matches!(call.owner, ToolOwner::App { .. })
        && built_in
            .iter()
            .any(|name| call.tool.eq_ignore_ascii_case(name))
    {
        return None;
    }
    let working = place.folders.cwd().path().to_path_buf();
    if let ToolOwner::Mcp(mcp) = &call.owner {
        return Some(Offer {
            subjects: vec![Subject::Server {
                server: mcp.server.clone(),
                tool: Some(mcp.tool.clone()),
                identity: Some(mcp.identity.clone()),
            }],
            folder: working,
            at: None,
        });
    }
    match &call.target {
        Target::Unclear => None,
        Target::Other => Some(Offer {
            subjects: vec![call.by_name()],
            folder: working,
            at: None,
        }),
        Target::Path(path) | Target::Remove(path) => Some(Offer {
            subjects: vec![call.by_name()],
            folder: place
                .folders
                .locate(path)
                .map_or(working, |located| located.folder.path().to_path_buf()),
            at: None,
        }),
        Target::Command { command, cwd } => {
            let runs = command_place(command, cwd.as_deref(), place)?;
            // The answer to an unconfined call is one about running it so: rules without that word do not count.
            let known: Vec<&CommandRule> = rules
                .iter()
                .filter(|rule| rule.effect == Effect::Allow && rule.unconfined == call.unconfined)
                .filter_map(|rule| match &rule.subject {
                    Subject::Command(command) if runs.within(&rule.source, command) => {
                        Some(command)
                    }
                    _ => None,
                })
                .collect();
            let scope = place.scope(&runs.start);
            let offered = command_rule::derive(command, &known, &scope).ok()?;
            let whole = offered.iter().any(|rule| rule.words().is_none());
            let folder = if whole { runs.start_owner } else { runs.owner };
            Some(Offer {
                subjects: offered.into_iter().map(Subject::Command).collect(),
                folder,
                at: Some(runs.at),
            })
        }
        Target::Change(_) => {
            let located = place.change(call)?;
            let folder = located.folder.path().to_path_buf();
            Some(Offer {
                subjects: vec![Subject::Edit {
                    folder: Some(folder.clone()),
                    path: ".".into(),
                }],
                folder,
                at: None,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_rejecting_path_from_the_root_is_about_every_drive_of_windows() {
        for target in [
            r"C:\etc\hosts",
            r"d:\ETC\hosts",
            r"\\?\E:\etc",
            "C:/etc/a/b",
        ] {
            assert!(super::on_any_drive(target, "/etc", false), "{target}");
            assert!(super::on_any_drive(target, r"\etc", false), "{target}");
            assert!(super::on_any_drive(target, "/", false), "{target}");
        }
        for target in [
            r"C:\etcetera",
            r"C:\work\etc",
            r"\\server\share\etc",
            "/etc",
            "",
        ] {
            assert!(!super::on_any_drive(target, "/etc", false), "{target}");
        }
        for path in ["etc", "C:/etc", r"\\server\share"] {
            assert!(!super::on_any_drive(r"C:\etc", path, false), "{path}");
        }
        // What is removed takes what it holds along.
        assert!(super::on_any_drive(r"D:\etc", "/etc/hosts", true));
        assert!(!super::on_any_drive(r"D:\etc", "/etc/hosts", false));
    }

    use super::*;

    #[test]
    fn a_rule_that_says_too_much_or_too_little_is_refused() {
        let project = RuleSource::Project("/p".into());
        let prefix = |words: Value, effect: &str| json!({"kind": "command_prefix", "words": words, "effect": effect});
        for value in [
            json!("bash"),
            json!({}),
            json!({"kind": "tool", "tool": "x"}),
            json!({"kind": "tool", "tool": "x", "effect": "deny"}),
            json!({"kind": "tool", "tool": "bash", "effect": "allow"}),
            json!({"kind": "tool", "tool": "Write", "effect": "allow"}),
            json!({"kind": "tool", "tool": "mcp__docs__search", "effect": "ask"}),
            json!({"kind": "tool", "tool": "x\u{202e}", "effect": "ask"}),
            json!({"kind": "tool", "tool": "x", "extra": "SECRET", "effect": "ask"}),
            json!({"kind": "other", "effect": "ask"}),
            prefix(json!([]), "allow"),
            prefix(json!("ls"), "allow"),
            prefix(json!(["ls", 1]), "allow"),
            prefix(json!(["sudo"]), "allow"),
            prefix(json!(["git"]), "allow"),
            prefix(json!(["a", "x\ny"]), "allow"),
            json!({"kind": "command_exact", "command": "", "effect": "allow"}),
            json!({"kind": "command_exact", "command": "make", "folder": "/p", "effect": "allow"}),
            json!({"kind": "edit", "path": "../x", "effect": "allow"}),
            json!({"kind": "edit", "path": "/etc", "effect": "allow"}),
            json!({"kind": "edit", "path": "*.rs", "effect": "reject"}),
            json!({"kind": "edit", "path": "~/x", "effect": "reject"}),
            json!({"kind": "server", "server": "docs", "identity": "x", "effect": "allow"}),
        ] {
            let error = Rule::from_json(&value, project.clone()).expect_err(&value.to_string());
            assert!(!error.contains("SECRET"), "{error}");
        }
        for value in [
            prefix(json!(["sudo"]), "reject"),
            prefix(json!(["cargo", "test"]), "allow"),
            prefix(json!(["./build.sh"]), "allow"),
            json!({"kind": "command_exact", "command": "make a", "effect": "allow"}),
            json!({"kind": "edit", "path": "/etc", "effect": "reject"}),
            json!({"kind": "edit", "path": "src", "effect": "allow"}),
            json!({"kind": "tool", "tool": "fetch_page", "effect": "allow"}),
            json!({"kind": "server", "server": "docs", "effect": "allow"}),
        ] {
            let read = Rule::from_json(&value, project.clone()).unwrap();
            assert_eq!(read.to_json(), value);
            assert_eq!(
                read.id(),
                Rule::from_json(&value, project.clone()).unwrap().id()
            );
        }
        // The user's file belongs to no folder: a command that depends on one names it.
        let make = json!({"kind": "command_exact", "command": "make", "effect": "allow"});
        assert!(Rule::from_json(&make, RuleSource::User).is_err());
        let mut bound = make;
        bound["folder"] = json!("work/app");
        assert!(Rule::from_json(&bound, RuleSource::User).is_err());
        if cfg!(windows) {
            // of no drive, or of no folder of it: neither says where
            for folder in [r"\work\app", "/work/app", "C:work"] {
                bound["folder"] = json!(folder);
                assert!(Rule::from_json(&bound, RuleSource::User).is_err());
            }
        }
        bound["folder"] = json!(absolute("work"));
        let read = Rule::from_json(&bound, RuleSource::User).unwrap();
        assert_eq!(read.to_json(), bound);
        // Kept for one project, it is not about another one.
        let other = RuleSource::Folder(absolute("other").into());
        assert!(Rule::from_json(&bound, other).is_err());
    }

    #[test]
    fn a_path_is_under_a_folder_as_the_file_system_compares_names() {
        let under =
            |path: &str, ignores_case| under_on(Path::new(path), Path::new("/w/Src"), ignores_case);
        for (path, exact, folded) in [
            ("/w/Src/a", true, true),
            ("/w/Src", true, true),
            ("/w/src/a", false, true),
            ("/W/SRC/A", false, true),
            ("/w/Srcs/a", false, false),
            ("/w", false, false),
        ] {
            assert_eq!(
                (under(path, false), under(path, true)),
                (exact, folded),
                "{path}"
            );
        }
    }

    #[test]
    fn a_restricting_path_with_a_backslash_has_both_readings() {
        assert_eq!(
            restricted_paths(r"src\a", false),
            [r"src\a".to_string(), "src/a".to_string()]
        );
        assert_eq!(restricted_paths(r"src\a", true), [r"src\a"]);
        assert_eq!(restricted_paths("src/a", false), ["src/a"]);
    }

    /// An absolute path of this system.
    fn absolute(name: &str) -> String {
        let root = if cfg!(windows) { r"C:\" } else { "/" };
        format!("{root}{name}")
    }

    /// A session's rule is a request: its stray member is named as any other. A file's keeps the file's words.
    #[test]
    fn a_member_a_rule_does_not_have_is_named_for_a_session_and_not_for_a_file() {
        let value = json!({"kind": "tool", "tool": "fetch_page", "effect": "ask", "efect": "ask"});
        assert_eq!(
            Rule::from_json(&value, RuleSource::Session).unwrap_err(),
            "unknown option 'efect'; options are [effect, kind, tool]"
        );
        assert_eq!(
            Rule::from_json(&value, RuleSource::User).unwrap_err(),
            "unknown key; a rule of this kind has tool, kind, effect"
        );
    }

    #[test]
    fn no_rule_stores_a_secret() {
        const PLANTED: &str = "q7Zx9Lm2Vb4Nk8Rt6Yw1";
        for value in [
            json!({"kind": "command_exact", "command": format!("curl --token {PLANTED}"), "folder": absolute("p"), "effect": "allow"}),
            json!({"kind": "command_prefix", "words": ["curl", "--token", PLANTED], "effect": "allow"}),
            json!({"kind": "command_prefix", "words": ["curl", format!("sk-{PLANTED}")], "effect": "reject"}),
            json!({"kind": "tool", "tool": format!("ghp_{PLANTED}"), "effect": "ask"}),
        ] {
            let error = Rule::from_json(&value, RuleSource::Session).unwrap_err();
            assert!(
                error.contains("credential") && !error.contains(PLANTED),
                "{error}"
            );
        }
    }
}
