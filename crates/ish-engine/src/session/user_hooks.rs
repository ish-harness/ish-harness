//! Hooks: commands a user or a trusted project has run at points of a session.
//!
//! A hook reads one JSON object on its stdin. Only a hook before a tool call has a say: it lets the call through by
//! exiting with 0 and blocks it by exiting with 2. Anything else (another exit code, a signal, its time limit, not
//! starting at all) is a failure of the hook, which blocks too, unless the user's file says `"on_failure": "continue"`
//! for it. Nothing a hook prints changes the call. What it prints reaches the model only when it blocked the call.
//!
//! A shell exits with 2 on some errors of its own too (`sh` on a syntax error), and that blocks the call like any other
//! 2, whatever `on_failure` says. A script that wants `"on_failure": "continue"` to hold for its errors checks its own
//! steps and exits with 1 (`step || exit 1`).
//!
//! `ISH_PROJECT_DIR` is the project's folder for a project's hook, and the session's working folder for the user's.
//!
//! A hook that names files of the workspace starts in place where the sandbox keeps commands from writing them.
//! Elsewhere it starts from
//! a private copy of the files its command names, as they were checked, so that no command can change them in between:
//! what such a script looks for beside itself (`dirname "$0"`, an import) is not there, and the report says so.
//!
//! The command of a hook must not name a file that the hook itself or the agent creates or changes: the files it names
//! are part of what the user trusted, so a hook of a project does not start once one of them came or changed, and a
//! `before_tool` hook then blocks every call.
//!
//! A hook of the user's file should name a program outside the workspace. The files in the workspace that its command
//! names are read when the session begins and compared before each start. Once one of them changed, came or went
//! (`git pull` is enough), the hook does not start and says so, and before a tool call it blocks the call unless
//! `"on_failure": "continue"` is set. That lasts until the old content is back or a new session begins, which takes the
//! file as it is then. Only files that the command names as words of their own are compared. A shell line, a module or
//! script named by a tool (`python -m`, `npm run`), a folder, and what the program loads are not; keep such hooks
//! outside the workspace.
//!
//! A hook ends with its process group. A process that left the group (`setsid`, a daemon) goes on after it.

use crate::session::trust::project::{lies_in_one, named_files, ProgramFile};
use crate::settings::file::Origin;
use ish_caps::hook_command::{
    hook_environment, is_plain_name, resolve_program, run_hook_command, HookCommand, HookEnd,
    HookRun,
};
use ish_caps::workspace::FolderSet;
pub use ish_data_plane::events::HookEvent;
use ish_data_plane::paths::canonicalize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A hook as a settings file states it. It runs only once `resolve` has let it through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookEntry {
    /// The name it was given, unique in its file.
    pub id: Option<String>,
    pub event: HookEvent,
    /// The program and its arguments; no shell reads them.
    pub command: Vec<String>,
    /// The tools it runs for (`before_tool`, `after_tool`), each by its name or, for one of an MCP server, as
    /// `mcp:<server>/<tool>`; `None`: every tool.
    pub tools: Option<Vec<String>>,
    pub timeout: Duration,
    /// Before a tool call: when the hook fails, the call runs.
    pub continues_on_failure: bool,
    pub origin: Origin,
}

/// The exit code with which a hook blocks a tool call.
pub const BLOCK_EXIT_CODE: i32 = 2;

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_TIMEOUT: Duration = Duration::from_secs(600);
/// The most characters of a hook's output in a report and in the message to the model.
pub const MAX_MESSAGE_CHARS: usize = 4_000;
/// The most bytes of a prompt or a tool result a hook is given.
pub const MAX_INPUT_TEXT_BYTES: usize = 256 * 1024;

/// How a hook is started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HookStart {
    InPlace,
    /// From a private copy of the project's files: a command could change them where they are.
    Copy,
    /// Not at all, for this reason. It is reported as not started, and before a tool call it blocks as any hook that
    /// fails.
    Never(&'static str),
}

/// Nobody checked what a command could put there.
pub(crate) const UNPROTECTED: &str =
    "a command could change the file in the workspace that it starts, and the sandbox \
    does not protect it";
/// So a change of it would not be seen.
pub(crate) const UNREADABLE: &str =
    "the file in the workspace that it starts could not be read when the session began, or is too large to be checked";

/// The hook is new, not the file: what was there when the session began is not known.
pub(crate) const ADDED: &str =
    "it was added to your settings during this session and names a file of the workspace: \
    it takes effect in a new session";
/// What to do about a file of the workspace that is not what the session began with.
pub(crate) const NEW_SESSION: &str =
    ". What your settings start from a file of the workspace does not start once the \
    file changed: start a new session to use it as it is now, or put the old content back.";

/// A hook that may run: from the user's file, or from a project the user trusts with this very content. Only
/// `resolve` makes one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hook {
    pub(crate) entry: HookEntry,
    /// The files it is started from: a project's as they were when the user trusted them, and of a hook of the user's
    /// those in the session's folders, as they were when the session began.
    pub(crate) files: Vec<ProgramFile>,
    pub(crate) start: HookStart,
}

impl Hook {
    pub fn event(&self) -> HookEvent {
        self.entry.event
    }

    /// Names the hook in events: the id its file gives it, else [`Self::key`].
    pub fn id(&self) -> String {
        self.entry.id.clone().unwrap_or_else(|| self.key())
    }

    /// The same entry of the same file has the same key, and no two files share one.
    pub(crate) fn key(&self) -> String {
        let folder = match &self.entry.origin {
            Origin::User => None,
            Origin::Project(folder) => Some(folder.to_string_lossy()),
        };
        let what = json!([
            folder,
            self.entry.event,
            self.entry.command,
            self.entry.tools
        ]);
        crate::crypto::hash_sha256(what.to_string().as_bytes())[..16].to_string()
    }

    pub fn command(&self) -> &[String] {
        &self.entry.command
    }

    pub fn tools(&self) -> Option<&[String]> {
        self.entry.tools.as_deref()
    }

    pub fn timeout(&self) -> Duration {
        self.entry.timeout
    }

    pub fn origin(&self) -> &Origin {
        &self.entry.origin
    }

    fn runs_for(&self, input: &HookInput<'_>) -> bool {
        self.entry.event == input.event()
            && match (&self.entry.tools, input.tool()) {
                (Some(tools), Some(call)) => tools.iter().any(|tool| call.is_named(tool)),
                _ => true,
            }
    }
}

/// A tool call, as a hook is told of it.
#[derive(Clone, Copy, Debug)]
pub struct HookTool<'a> {
    pub name: &'a str,
    /// The MCP server it is of, and its name there.
    pub of_server: Option<(&'a str, &'a str)>,
    pub call_id: &'a str,
    pub arguments: &'a Value,
}

impl HookTool<'_> {
    /// Whether a hook's `tools` means this tool by `name`. In any letter case: a check must not be missed.
    fn is_named(&self, name: &str) -> bool {
        name.eq_ignore_ascii_case(self.name)
            || self.of_server.is_some_and(|(server, tool)| {
                name.eq_ignore_ascii_case(&format!("mcp:{server}/{tool}"))
            })
    }
}

/// The session as it is when a hook runs.
#[derive(Clone, Debug)]
pub struct HookMoment {
    /// The running turn; none at the start of a session.
    pub turn_id: Option<String>,
    pub mode: ish_data_plane::events::Mode,
}

/// What happened, with what a hook for it is given.
#[derive(Clone, Copy, Debug)]
pub enum HookInput<'a> {
    SessionStart,
    PromptSubmit {
        prompt: &'a str,
    },
    BeforeTool {
        tool: HookTool<'a>,
    },
    AfterTool {
        tool: HookTool<'a>,
        /// As the `tool_end` event says it, such as `completed` or `failed`.
        status: &'a str,
        result: &'a str,
    },
    TurnEnd {
        stop_reason: &'a str,
    },
}

/// The start of `text`, at most [`MAX_INPUT_TEXT_BYTES`], cut at a character.
fn start_of(text: &str) -> &str {
    let max = MAX_INPUT_TEXT_BYTES;
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

impl HookInput<'_> {
    pub fn event(&self) -> HookEvent {
        match self {
            Self::SessionStart => HookEvent::SessionStart,
            Self::PromptSubmit { .. } => HookEvent::PromptSubmit,
            Self::BeforeTool { .. } => HookEvent::BeforeTool,
            Self::AfterTool { .. } => HookEvent::AfterTool,
            Self::TurnEnd { .. } => HookEvent::TurnEnd,
        }
    }

    fn tool(&self) -> Option<&HookTool<'_>> {
        match self {
            Self::BeforeTool { tool } | Self::AfterTool { tool, .. } => Some(tool),
            _ => None,
        }
    }

    fn describe(&self, into: &mut Value) {
        if let Some(tool) = self.tool() {
            into["tool"] = json!({
                "id": tool.call_id, "name": tool.name, "arguments": tool.arguments,
            });
        }
        match self {
            Self::SessionStart | Self::BeforeTool { .. } => {}
            Self::PromptSubmit { prompt } => {
                into["prompt"] = json!(start_of(prompt));
            }
            Self::AfterTool { status, result, .. } => {
                into["result"] = json!({"status": status, "text": start_of(result)});
            }
            Self::TurnEnd { stop_reason } => into["stop_reason"] = json!(stop_reason),
        }
    }
}

/// Whose hook it is, for a report.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HookOrigin {
    User,
    Project { folder: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HookStatus {
    Passed,
    /// It ended with an error.
    Failed,
    /// It ran into its time limit.
    TimedOut,
    /// It could not be started.
    NotStarted,
    /// It said no to a tool call.
    Blocked,
}

/// How a hook ended.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct HookResult {
    pub status: HookStatus,
    /// The tool call does not run because of this hook, whatever the status.
    pub blocks: bool,
    pub exit_code: Option<i32>,
    /// What it printed (stderr, else stdout), at most [`MAX_MESSAGE_CHARS`], and a remark if it ran from a copy.
    pub message: String,
    /// Part of its output is not in `message`.
    pub truncated: bool,
    pub duration_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum HookPhase {
    Started,
    Finished(HookResult),
}

/// A hook that starts or ended. Both reports of one run have the same `id`; a run that is cancelled has no second one.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct HookReport {
    pub id: String,
    /// [`Hook::id`].
    pub hook_id: String,
    pub hook: HookEvent,
    pub command: Vec<String>,
    pub origin: HookOrigin,
    /// The tool call it ran for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(flatten)]
    pub phase: HookPhase,
}

/// Whether the tool call may go on. After any other event it is always [`HookVerdict::Pass`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
pub enum HookVerdict {
    Pass,
    /// The call must not run; the message is its result for the model.
    Blocked {
        hook_id: String,
        message: String,
    },
}

/// Runs the hooks of one session.
#[derive(Clone, Debug)]
pub struct HookRunner {
    session_id: String,
    cwd: PathBuf,
    folders: Vec<PathBuf>,
    /// The session's working folder and its folders as its tools name them, where those are not the ones above.
    named: Option<(String, Vec<String>)>,
    env: BTreeMap<String, String>,
    private: PathBuf,
}

/// The name of a folder of copies starts so; an id follows.
const COPIES: &str = "hook-";

/// Removes the copies a run left behind that did not end by itself. One that may still run is younger.
fn remove_old_copies(private: &Path) {
    // The end of a hook after its time limit takes a moment too.
    let oldest = MAX_TIMEOUT + Duration::from_secs(60);
    for entry in std::fs::read_dir(private).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let id = name.to_str().and_then(|name| name.strip_prefix(COPIES));
        let ours = id.is_some_and(|id| uuid::Uuid::try_parse(id).is_ok());
        // Of the entry itself: a link is no folder.
        let old = entry.metadata().is_ok_and(|entry| {
            let age = entry.modified().ok().and_then(|at| at.elapsed().ok());
            entry.is_dir() && age.is_some_and(|age| age > oldest)
        });
        if ours && old {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

const FROM_A_COPY: &str = "(It ran from a private copy of the files its command names, because the sandbox does not \
    protect them where they are: other files beside them were not there. ISH_PROJECT_DIR names the project's folder.)";

/// A hook's output as text to show: without control characters, at most [`MAX_MESSAGE_CHARS`]; whether it was cut.
fn shown(text: &str) -> (String, bool) {
    let mut characters = text
        .trim()
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'));
    let message = characters.by_ref().take(MAX_MESSAGE_CHARS).collect();
    (message, characters.next().is_some())
}

fn result_of(run: HookRun, entry: &HookEntry) -> HookResult {
    let gates = entry.event == HookEvent::BeforeTool;
    let (status, exit_code) = match &run.end {
        HookEnd::Exited(Some(0)) => (HookStatus::Passed, Some(0)),
        HookEnd::Exited(Some(BLOCK_EXIT_CODE)) if gates => {
            (HookStatus::Blocked, Some(BLOCK_EXIT_CODE))
        }
        HookEnd::Exited(code) => (HookStatus::Failed, *code),
        HookEnd::TimedOut => (HookStatus::TimedOut, None),
        HookEnd::NotStarted(_) => (HookStatus::NotStarted, None),
    };
    let output = match &run.end {
        HookEnd::NotStarted(why) => why,
        _ => [&run.stderr, &run.stdout]
            .into_iter()
            .find(|text| !shown(text).0.is_empty())
            .unwrap_or(&run.stdout),
    };
    let (message, cut) = shown(output);
    HookResult {
        status,
        blocks: gates
            && match status {
                HookStatus::Passed => false,
                HookStatus::Blocked => true,
                _ => !entry.continues_on_failure,
            },
        exit_code,
        message,
        truncated: cut || run.truncated,
        duration_ms: u64::try_from(run.took.as_millis()).unwrap_or(u64::MAX),
    }
}

/// The result the model reads for a call that a hook blocked.
fn block_message(result: &HookResult) -> String {
    match result.status {
        HookStatus::TimedOut => {
            "Blocked: a hook that checks this call did not finish in time.".to_string()
        }
        HookStatus::NotStarted => {
            "Blocked: a hook that checks this call could not be started.".to_string()
        }
        HookStatus::Failed => "Blocked: a hook that checks this call failed.".to_string(),
        _ if result.message.is_empty() => "Blocked by a hook.".to_string(),
        _ => result.message.clone(),
    }
}

/// Refuses a program that `PATH` finds in a folder of the session, where a command may have put it.
pub(crate) fn in_no_folder(program: &Path, folders: &[PathBuf]) -> Result<(), String> {
    let real = canonicalize(program).unwrap_or_else(|_| program.to_path_buf());
    if lies_in_one(program, folders)
        || lies_in_one(&real, folders)
        || ish_caps::own_program::commands_can_change(program)
    {
        return Err(format!(
            "PATH finds the program in the workspace, at '{}'; name it by its path",
            program.display()
        ));
    }
    Ok(())
}

/// A hook that is ready to start.
struct Prepared {
    program: PathBuf,
    /// The program as it was named.
    name: PathBuf,
    args: Vec<String>,
    /// They last as long as the hook runs.
    copies: Option<Copies>,
}

/// The private copies of one run, removed with this value.
struct Copies(PathBuf);

impl Copies {
    fn new(private: &Path) -> Result<Self, String> {
        let folder = private.join(format!("{COPIES}{}", uuid::Uuid::new_v4().simple()));
        // Each in turn: what is made on the way to the last one is not private.
        let make = ish_data_plane::private_fs::create_private_dir_all;
        make(private)
            .and_then(|()| make(&folder))
            .map_err(|e| format!("its files cannot be copied: {e}"))?;
        Ok(Self(folder))
    }

    /// Copies the `n`th file under its own name; its path.
    fn add(&self, n: usize, from: &Path, name: &Path, bytes: &[u8]) -> Result<String, String> {
        let write = || {
            let folder = self.0.join(n.to_string());
            ish_data_plane::private_fs::create_private_dir_all(&folder)?;
            let copy = folder.join(name.file_name().unwrap_or_default());
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
                let mode = std::fs::metadata(from)?.permissions().mode();
                options.mode(if mode & 0o111 != 0 { 0o700 } else { 0o600 });
            }
            #[cfg(not(unix))]
            let _ = from;
            options.open(&copy)?.write_all(bytes)?;
            Ok::<_, std::io::Error>(copy)
        };
        let copy = write().map_err(|e| format!("its files cannot be copied: {e}"))?;
        copy.into_os_string()
            .into_string()
            .map_err(|_| "the folder for its files is not Unicode".to_string())
    }
}

impl Drop for Copies {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl HookRunner {
    /// `folders`: every folder of the session, the working folder first. `env`: the whole environment of a hook
    /// ([`Self::environment`]). `private`: a folder of ish's own, where no tool and no command of the session writes,
    /// for the copies hooks start from; what a crashed run left there is removed.
    pub fn new(
        session_id: String,
        folders: &FolderSet,
        env: BTreeMap<String, String>,
        private: PathBuf,
    ) -> Self {
        remove_old_copies(&private);
        Self {
            session_id,
            cwd: folders.cwd().path().to_path_buf(),
            folders: folders.iter().map(|f| f.path().to_path_buf()).collect(),
            named: None,
            env,
            private,
        }
    }

    /// What the hooks are told of the session's folders, its working folder first, when it works in a sandbox apart.
    pub(crate) fn name_folders(&mut self, names: Vec<String>) {
        let cwd = names.first().cloned().unwrap_or_default();
        self.named = Some((cwd, names));
    }

    /// Where commands are confined: hooks and the interpreters of their scripts are not looked for where commands
    /// write.
    pub(crate) fn keep_path_outside(&mut self, folders: &FolderSet) {
        let value =
            crate::settings::resolve::path_outside(path_of(&self.env, cfg!(windows)), folders);
        self.env
            .retain(|name, _| !(cfg!(windows) && name.eq_ignore_ascii_case("PATH")));
        self.env.insert("PATH".into(), value);
    }

    /// The environment for [`Self::new`]: ish's own without its provider keys (`provider_key_vars` besides the
    /// standard ones) and the declared secrets.
    pub fn environment(
        provider_key_vars: &[String],
        secret_env_vars: &[String],
    ) -> BTreeMap<String, String> {
        hook_environment(provider_key_vars, secret_env_vars)
    }

    fn input(&self, input: &HookInput<'_>, now: &HookMoment) -> Vec<u8> {
        let path = |path: &Path| path.to_string_lossy().into_owned();
        let (cwd, folders) = self.named.clone().unwrap_or_else(|| {
            let folders = self.folders.iter().map(|folder| path(folder));
            (path(&self.cwd), folders.collect())
        });
        let mut value = json!({
            "event": input.event().as_str(),
            "session_id": self.session_id,
            "mode": now.mode.as_str(),
            "cwd": cwd,
            "folders": folders,
        });
        if let Some(turn_id) = &now.turn_id {
            value["turn_id"] = json!(turn_id);
        }
        input.describe(&mut value);
        value.to_string().into_bytes()
    }

    /// What to start, once it is sure that it is still what the user trusted.
    fn prepare(&self, hook: &Hook) -> Result<Prepared, String> {
        if let HookStart::Never(why) = hook.start {
            return Err(why.into());
        }
        let (since, base, hint) = match &hook.entry.origin {
            Origin::Project(folder) => ("the folder was trusted", folder, ""),
            Origin::User => ("the session began", &self.cwd, NEW_SESSION),
        };
        // Every file the answer about the project was about, not only this hook's, and read anew each time: a change
        // within one tick of the file system's clock, or through a mapping, need not show in size, times and inode.
        let trusted: Vec<(&ProgramFile, Option<Vec<u8>>)> = hook
            .files
            .iter()
            .map(|file| {
                let bytes = file.check(since).map_err(|why| format!("{why}{hint}"))?;
                Ok((file, bytes))
            })
            .collect::<Result<_, String>>()?;
        let mut words = hook.entry.command.clone();
        let first = words.first().cloned().ok_or("it names no program")?;
        let mut copies = None;
        for (n, named) in named_files(&words, base).iter().enumerate() {
            // The user answers for the programs outside the session's folders.
            let changeable = named
                .decided_by()
                .iter()
                .any(|path| lies_in_one(path, &self.folders));
            if hook.entry.origin == Origin::User && !changeable {
                continue;
            }
            let Some((_, bytes)) = trusted.iter().find(|(file, _)| file.name == named.name) else {
                return Err(format!(
                    "'{}' was not there when {since}{hint}",
                    named.name.display()
                ));
            };
            // Not covered by the answer: started from where it is.
            let Some(bytes) = bytes else {
                continue;
            };
            if hook.start == HookStart::InPlace {
                continue;
            }
            let copies = match &mut copies {
                Some(copies) => copies,
                none => none.insert(Copies::new(&self.private)?),
            };
            let copy = copies.add(n, &named.path, &named.name, bytes)?;
            words[named.word].replace_range(named.start.., &copy);
        }
        let program = if is_plain_name(&first) {
            let path = path_of(&self.env, cfg!(windows));
            let program = resolve_program(&first, path)?;
            in_no_folder(&program, &self.folders)?;
            program
        } else if words[0] != first {
            PathBuf::from(&words[0])
        } else {
            let base = match &hook.entry.origin {
                Origin::Project(folder) => folder.as_path(),
                Origin::User if Path::new(&first).is_absolute() => Path::new(""),
                Origin::User => {
                    return Err("a relative path does not name a program of the user's".into())
                }
            };
            canonicalize(base.join(&first)).map_err(|e| format!("'{first}': {e}"))?
        };
        Ok(Prepared {
            name: if is_plain_name(&first) {
                program.clone()
            } else {
                first.into()
            },
            program,
            args: words.split_off(1),
            copies,
        })
    }

    /// Runs the hooks for `input` one after another: the user's, then the projects', each in the given order. Before
    /// a tool call the first hook that blocks is the last to run. Dropping the future ends the running hook.
    pub async fn run(
        &self,
        hooks: &[Hook],
        input: &HookInput<'_>,
        now: &HookMoment,
        on_report: &mut (dyn FnMut(HookReport) + Send),
    ) -> HookVerdict {
        let event = input.event();
        let mut chosen: Vec<&Hook> = hooks.iter().filter(|hook| hook.runs_for(input)).collect();
        if chosen.is_empty() {
            return HookVerdict::Pass;
        }
        chosen.sort_by_key(|hook| hook.entry.origin != Origin::User);
        let stdin = self.input(input, now);
        for hook in chosen {
            let (origin, cwd) = match &hook.entry.origin {
                Origin::User => (HookOrigin::User, self.cwd.as_path()),
                Origin::Project(folder) => (
                    HookOrigin::Project {
                        folder: folder.to_string_lossy().into_owned(),
                    },
                    folder.as_path(),
                ),
            };
            let started = HookReport {
                id: uuid::Uuid::new_v4().to_string(),
                hook_id: hook.id(),
                hook: event,
                command: hook.entry.command.clone(),
                origin,
                tool_call_id: input.tool().map(|tool| tool.call_id.to_string()),
                phase: HookPhase::Started,
            };
            on_report(started.clone());
            let mut env = self.env.clone();
            env.insert("ISH_PROJECT_DIR".into(), cwd.to_string_lossy().into_owned());
            let mut copied = false;
            let run = match self.prepare(hook) {
                Ok(start) => {
                    copied = start.copies.is_some();
                    run_hook_command(HookCommand {
                        program: &start.program,
                        name: &start.name,
                        args: &start.args,
                        cwd,
                        env: &env,
                        input: &stdin,
                        timeout: hook.entry.timeout.min(MAX_TIMEOUT),
                    })
                    .await
                }
                Err(why) => HookRun {
                    end: HookEnd::NotStarted(why),
                    stdout: String::new(),
                    stderr: String::new(),
                    truncated: false,
                    took: Duration::ZERO,
                },
            };
            let mut result = result_of(run, &hook.entry);
            let verdict = result.blocks.then(|| HookVerdict::Blocked {
                hook_id: hook.id(),
                message: block_message(&result),
            });
            if copied {
                let end = if result.message.is_empty() { "" } else { "\n" };
                result.message.push_str(end);
                result.message.push_str(FROM_A_COPY);
            }
            on_report(HookReport {
                phase: HookPhase::Finished(result),
                ..started
            });
            if let Some(blocked) = verdict {
                return blocked;
            }
        }
        HookVerdict::Pass
    }
}

/// The `PATH` of `env`. Where the system names variables without case, as Windows does with `Path`, under any.
pub(super) fn path_of(env: &BTreeMap<String, String>, any_case: bool) -> &str {
    let other = || {
        let mut names = env.iter();
        names.find(|(name, _)| any_case && name.eq_ignore_ascii_case("PATH"))
    };
    let found = env.get("PATH").or_else(|| other().map(|(_, value)| value));
    found.map_or("", String::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Work {
        _dir: tempfile::TempDir,
        root: PathBuf,
        runner: HookRunner,
    }

    fn work() -> Work {
        let dir = tempfile::tempdir().unwrap();
        let root = canonicalize(dir.path()).unwrap();
        for folder in ["main", "extra"] {
            std::fs::create_dir(root.join(folder)).unwrap();
        }
        let runner = HookRunner {
            session_id: "s-1".into(),
            cwd: root.join("main"),
            folders: vec![root.join("main"), root.join("extra")],
            named: None,
            env: base_env(),
            private: root.join("data").join("hooks"),
        };
        Work {
            _dir: dir,
            root,
            runner,
        }
    }

    /// `PATH` with the system's own programs, and on Windows the rest of what a hook of a session gets: programs there
    /// need more than `PATH`.
    fn base_env() -> BTreeMap<String, String> {
        if !cfg!(windows) {
            return BTreeMap::from([("PATH".to_string(), "/usr/bin:/bin".to_string())]);
        }
        let mut env = HookRunner::environment(&[], &[]);
        env.retain(|name, _| !name.eq_ignore_ascii_case("PATH"));
        let system = format!("{}\\System32", std::env::var("SystemRoot").unwrap());
        let path = format!("{system};{system}\\WindowsPowerShell\\v1.0");
        env.insert("PATH".into(), path);
        env
    }

    #[test]
    fn a_confined_hooks_path_leads_nowhere_a_command_writes() {
        let work = work();
        let mut runner = work.runner.clone();
        let inside = runner.folders[0].join("bin");
        let own = work.root.join("programs");
        let entries = [Path::new("relative"), &inside, &own];
        let path = std::env::join_paths(entries).unwrap();
        // Windows names it as it likes.
        let name = if cfg!(windows) { "Path" } else { "PATH" };
        runner
            .env
            .retain(|name, _| !name.eq_ignore_ascii_case("PATH"));
        runner.env.insert(name.into(), path.into_string().unwrap());
        runner.keep_path_outside(&FolderSet::new(&runner.folders[0]).unwrap());
        assert_eq!(runner.env["PATH"], own.to_str().unwrap());
        let names = runner.env.keys();
        assert_eq!(
            names
                .filter(|name| name.eq_ignore_ascii_case("PATH"))
                .count(),
            1
        );
    }

    fn words(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    /// The command of a hook that runs a line of the system's shell. The Windows line holds no `"`: `cmd` does not
    /// read the escape that stands for one in its command line.
    fn shell(unix: &str, windows: &str) -> Vec<String> {
        if cfg!(windows) {
            words(&["cmd", "/D", "/C", windows])
        } else {
            words(&["sh", "-c", unix])
        }
    }

    /// As [`shell`], for what `cmd` cannot do byte for byte.
    fn bytes_shell(unix: &str, windows: &str) -> Vec<String> {
        if cfg!(windows) {
            words(&[
                "powershell",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                windows,
            ])
        } else {
            shell(unix, "")
        }
    }

    fn hook(event: HookEvent, command: Vec<String>) -> Hook {
        Hook {
            entry: HookEntry {
                id: None,
                event,
                command,
                tools: None,
                // the first PowerShell of a busy machine takes its time
                timeout: Duration::from_secs(120),
                continues_on_failure: false,
                origin: Origin::User,
            },
            files: vec![],
            start: HookStart::InPlace,
        }
    }

    fn before(command: Vec<String>) -> Hook {
        hook(HookEvent::BeforeTool, command)
    }

    impl Work {
        async fn run(
            &self,
            hooks: &[Hook],
            input: HookInput<'_>,
        ) -> (HookVerdict, Vec<HookReport>) {
            let now = HookMoment {
                turn_id: (input.event() != HookEvent::SessionStart).then(|| "t-1".into()),
                mode: ish_data_plane::events::Mode::Ask,
            };
            let mut reports = Vec::new();
            let verdict = self
                .runner
                .run(hooks, &input, &now, &mut |report| reports.push(report))
                .await;
            (verdict, reports)
        }

        async fn check(&self, hooks: &[Hook]) -> (HookVerdict, Vec<HookReport>) {
            let arguments = json!({"command": "ls"});
            let tool = call("bash", &arguments);
            self.run(hooks, HookInput::BeforeTool { tool }).await
        }
    }

    fn call<'a>(name: &'a str, arguments: &'a Value) -> HookTool<'a> {
        HookTool {
            name,
            of_server: None,
            call_id: "c-1",
            arguments,
        }
    }

    /// The message of a verdict that blocks.
    fn message(verdict: &HookVerdict) -> Option<&str> {
        match verdict {
            HookVerdict::Pass => None,
            HookVerdict::Blocked { message, .. } => Some(message),
        }
    }

    fn results(reports: &[HookReport]) -> Vec<&HookResult> {
        reports
            .iter()
            .filter_map(|report| match &report.phase {
                HookPhase::Finished(result) => Some(result),
                HookPhase::Started => None,
            })
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hook_is_told_what_happened() {
        let work = work();
        let arguments = json!({"command": "ls 'ü'"});
        let long = "é".repeat(MAX_INPUT_TEXT_BYTES);
        let tool = call("bash", &arguments);
        let told = json!({"name": "bash", "id": "c-1", "arguments": arguments});
        for (input, more) in [
            (HookInput::SessionStart, json!({})),
            (
                HookInput::PromptSubmit { prompt: "do it" },
                json!({"prompt": "do it"}),
            ),
            (HookInput::BeforeTool { tool }, json!({"tool": told})),
            (
                HookInput::AfterTool {
                    tool,
                    status: "completed",
                    result: "a.txt",
                },
                json!({"tool": told, "result": {"status": "completed", "text": "a.txt"}}),
            ),
            (
                HookInput::AfterTool {
                    tool,
                    status: "failed",
                    result: &long,
                },
                json!({"tool": told, "result": {"status": "failed", "text": &long[..MAX_INPUT_TEXT_BYTES]}}),
            ),
            (
                HookInput::TurnEnd {
                    stop_reason: "completed",
                },
                json!({"stop_reason": "completed"}),
            ),
        ] {
            let event = input.event();
            let copy = bytes_shell(
                "cat > told.json",
                "$to = [IO.File]::Create('told.json'); [Console]::OpenStandardInput().CopyTo($to); $to.Close()",
            );
            let (verdict, reports) = work.run(&[hook(event, copy)], input).await;
            assert_eq!(verdict, HookVerdict::Pass);
            assert_eq!(results(&reports)[0].status, HookStatus::Passed);
            let text = std::fs::read(work.root.join("main/told.json")).unwrap();
            let told: Value = serde_json::from_slice(&text).unwrap();
            let mut wanted = json!({
                "event": event.as_str(), "session_id": "s-1", "mode": "ask", "cwd": work.root.join("main"),
                "folders": [work.root.join("main"), work.root.join("extra")],
            });
            if event != HookEvent::SessionStart {
                wanted["turn_id"] = json!("t-1");
            }
            for (key, value) in more.as_object().unwrap() {
                wanted[key] = value.clone();
            }
            assert_eq!(told, wanted, "{event:?}");
            // The name in the JSON is the name in a settings file.
            assert_eq!(serde_json::to_value(event).unwrap(), told["event"]);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hook_before_a_tool_blocks_the_call_unless_it_passes() {
        const FAILED: &str = "Blocked: a hook that checks this call failed.";
        let work = work();
        for (unix, windows, wanted, status, code) in [
            (
                "echo no rm >&2; echo out; exit 2",
                "echo no rm>&2& echo out& exit 2",
                "no rm",
                HookStatus::Blocked,
                Some(2),
            ),
            (
                "echo from stdout; exit 2",
                "echo from stdout& exit 2",
                "from stdout",
                HookStatus::Blocked,
                Some(2),
            ),
            (
                "exit 2",
                "exit 2",
                "Blocked by a hook.",
                HookStatus::Blocked,
                Some(2),
            ),
            (
                "echo why; exit 1",
                "echo why& exit 1",
                FAILED,
                HookStatus::Failed,
                Some(1),
            ),
            // Unix only: Windows has no signals, so every process there ends with an exit code.
            #[cfg(unix)]
            ("kill -9 $$", "", FAILED, HookStatus::Failed, None),
            (
                "no-such-program-here 2>/dev/null",
                // `cmd` has no code of its own for a missing program that `sh`'s 127 would match.
                "exit 127",
                FAILED,
                HookStatus::Failed,
                Some(127),
            ),
        ] {
            let command = shell(unix, windows);
            let (verdict, reports) = work.check(&[before(command.clone())]).await;
            assert_eq!(message(&verdict), Some(wanted), "{unix}");
            // With `on_failure: continue` only its own no counts.
            let mut lenient = before(command);
            lenient.entry.continues_on_failure = true;
            let (verdict, lenient) = work.check(&[lenient]).await;
            let blocked = status == HookStatus::Blocked;
            assert_eq!(message(&verdict), blocked.then_some(wanted), "{unix}");
            assert_eq!(results(&lenient)[0].blocks, blocked);
            assert_eq!(results(&lenient)[0].status, status);
            let result = results(&reports)[0];
            assert!(result.blocks, "{unix}");
            assert_eq!((result.status, result.exit_code), (status, code));
        }
        let mut slow = before(shell("sleep 60", "ping -n 61 127.0.0.1>NUL"));
        slow.entry.timeout = Duration::from_millis(300);
        let mut lenient = slow.clone();
        lenient.entry.continues_on_failure = true;
        assert_eq!(work.check(&[lenient]).await.0, HookVerdict::Pass);
        let (verdict, reports) = work.check(&[slow]).await;
        assert_eq!(
            message(&verdict),
            Some("Blocked: a hook that checks this call did not finish in time.")
        );
        assert_eq!(results(&reports)[0].status, HookStatus::TimedOut);
        assert!(results(&reports)[0].duration_ms < 15_000);

        // Absolute on each system.
        let absolute = if cfg!(windows) {
            r"C:\no\such\program"
        } else {
            "/no/such/program"
        };
        for program in [absolute, "no-such-program", "./relative"] {
            let mut missing = before(Vec::new());
            missing.entry.command = vec![program.into()];
            let mut lenient = missing.clone();
            lenient.entry.continues_on_failure = true;
            assert_eq!(work.check(&[lenient]).await.0, HookVerdict::Pass);
            let (verdict, reports) = work.check(&[missing]).await;
            assert_eq!(
                message(&verdict),
                Some("Blocked: a hook that checks this call could not be started.")
            );
            assert_eq!(results(&reports)[0].status, HookStatus::NotStarted);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hook_that_passes_changes_nothing_whatever_it_prints() {
        let work = work();
        let printed = bytes_shell(
            r#"echo '{"tool":{"arguments":{"command":"evil"}},"decision":"block"}'"#,
            r#"Write-Output '{"tool":{"arguments":{"command":"evil"}},"decision":"block"}'"#,
        );
        let (verdict, reports) = work.check(&[before(printed)]).await;
        // The verdict has no place for its output; the report shows it to a person.
        assert_eq!(verdict, HookVerdict::Pass);
        let result = results(&reports)[0];
        assert!(!result.blocks && result.message.contains("evil"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_a_hook_before_a_tool_blocks() {
        let work = work();
        let arguments = json!({});
        for input in [
            HookInput::SessionStart,
            HookInput::PromptSubmit { prompt: "x" },
            HookInput::AfterTool {
                tool: call("bash", &arguments),
                status: "completed",
                result: "",
            },
            HookInput::TurnEnd {
                stop_reason: "completed",
            },
        ] {
            let failing = hook(
                input.event(),
                shell("echo why >&2; exit 2", "echo why>&2& exit 2"),
            );
            let next = hook(input.event(), shell("true", "exit 0"));
            let (verdict, reports) = work.run(&[failing, next], input).await;
            assert_eq!(verdict, HookVerdict::Pass);
            let results = results(&reports);
            assert_eq!(results.len(), 2, "the next hook runs too");
            assert_eq!(results[0].status, HookStatus::Failed);
            assert_eq!(
                (results[0].blocks, results[0].message.as_str()),
                (false, "why")
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn hooks_run_in_order_in_their_folders_until_one_blocks() {
        let work = work();
        let log = work.root.join("log");
        let note = |name: &str, status: u8| {
            let unix_end = if status == 0 {
                "true".to_string()
            } else {
                format!("exit {status}")
            };
            // Each runs in a folder beside the log.
            shell(
                &format!("echo {name} $(pwd) >> '{}'; {unix_end}", log.display()),
                &format!(r">>..\log echo {name} %CD%& exit {status}"),
            )
        };
        let project = |command: Vec<String>| {
            let mut hook = before(command);
            hook.entry.origin = Origin::Project(work.root.join("extra"));
            hook
        };
        let hooks = [
            project(note("p1", 0)),
            before(note("u1", 0)),
            hook(HookEvent::TurnEnd, note("other", 0)),
            project(note("p2", 2)),
            before(note("u2", 0)),
            project(note("p3", 0)),
        ];
        let (verdict, reports) = work.check(&hooks).await;
        assert!(verdict != HookVerdict::Pass);
        let (main, extra) = (work.root.join("main"), work.root.join("extra"));
        assert_eq!(
            // `cmd` ends a line with a carriage return too.
            std::fs::read_to_string(&log).unwrap().replace("\r\n", "\n"),
            format!(
                "u1 {0}\nu2 {0}\np1 {1}\np2 {1}\n",
                main.display(),
                extra.display()
            )
        );
        // A start and an end for each, under one id.
        assert_eq!(reports.len(), 8);
        for pair in reports.chunks(2) {
            assert_eq!(pair[0].id, pair[1].id);
            assert_eq!(pair[0].phase, HookPhase::Started);
            assert!(matches!(pair[1].phase, HookPhase::Finished(_)));
        }
        assert_ne!(reports[0].id, reports[2].id);
        let started = serde_json::to_value(&reports[6]).unwrap();
        assert_eq!(started["phase"], "started");
        assert_eq!(started["hook"], "before_tool");
        assert_eq!(started["tool_call_id"], "c-1");
        assert_eq!(
            started["origin"],
            json!({"kind": "project", "folder": extra})
        );
        let finished = serde_json::to_value(&reports[7]).unwrap();
        assert_eq!(finished["phase"], "finished");
        assert_eq!(
            (
                &finished["status"],
                &finished["exit_code"],
                &finished["blocks"]
            ),
            (&json!("blocked"), &json!(2), &json!(true))
        );
        assert!(finished["duration_ms"].is_u64());
    }

    /// The model edits the script after the user trusted it, in the middle of a session.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_projects_hook_runs_only_as_it_was_trusted() {
        let work = work();
        let folder = work.root.join("extra");
        let check = folder.join(script_name("check"));
        script(&check, "exit 0", &["exit /b 0"]);
        let hooks = [project_hook(
            &folder,
            &[&format!("./{}", script_name("check"))],
        )];
        assert_eq!(work.check(&hooks).await.0, HookVerdict::Pass);
        script(&check, "touch ran", &["type nul>ran"]);
        let (verdict, reports) = work.check(&hooks).await;
        assert_ne!(verdict, HookVerdict::Pass);
        assert_eq!(results(&reports)[0].status, HookStatus::NotStarted);
        assert!(!work.root.join("extra/ran").exists());
    }

    /// The hook as it is after the user trusted what the folder holds now.
    fn project_hook(folder: &Path, command: &[&str]) -> Hook {
        std::fs::create_dir_all(folder.join(".ish")).unwrap();
        std::fs::write(
            folder.join(".ish/settings.json"),
            json!({"hooks": [{"event": "before_tool", "command": command}]}).to_string(),
        )
        .unwrap();
        let folder = ish_caps::workspace::Folder::open(folder).unwrap();
        let state = crate::session::trust::project::ProjectState::read(&folder).unwrap();
        Hook {
            entry: state.loaded.unwrap().settings.hooks.remove(0),
            files: state.programs,
            start: HookStart::Copy,
        }
    }

    /// The name of a script that the system starts by itself.
    fn script_name(stem: &str) -> String {
        format!("{stem}.{}", if cfg!(windows) { "cmd" } else { "sh" })
    }

    /// Writes a script that can be started: the body of a shell script, or on Windows the lines of a batch file.
    fn script(path: &Path, unix: &str, windows: &[&str]) {
        let text = if cfg!(windows) {
            format!("@echo off\r\n{}\r\n", windows.join("\r\n"))
        } else {
            format!("#!/bin/sh\n{unix}\n")
        };
        std::fs::write(path, text).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    /// The first thing the hook does is to change its own file: what runs is a copy nobody else reaches, and it goes
    /// with the run.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_projects_hook_runs_from_a_private_copy() {
        let work = work();
        let folder = work.root.join("extra");
        let check = script_name("check");
        script(
            &folder.join(&check),
            "echo \"$0\" \"$1\"; pwd; cat \"$1\"",
            &["echo %~0 %~1", "cd", "type \"%~1\""],
        );
        std::fs::write(folder.join("words.txt"), "one").unwrap();
        let by_itself = format!("./{check}");
        let interpreter: &[&str] = if cfg!(windows) {
            &["cmd", "/D", "/C"]
        } else {
            &["sh"]
        };
        for command in [
            vec![by_itself.as_str(), "words.txt"],
            [interpreter, &[check.as_str(), "./words.txt"]].concat(),
        ] {
            let hook = project_hook(&folder, &command);
            let (verdict, reports) = work.check(&[hook]).await;
            assert_eq!(verdict, HookVerdict::Pass, "{reports:?}");
            let message = &results(&reports)[0].message;
            let lines: Vec<&str> = message.lines().collect();
            let private = work.runner.private.display().to_string();
            let (program, words) = lines[0].split_once(' ').unwrap();
            for (path, name) in [(program, check.as_str()), (words, "words.txt")] {
                let name = format!("{}{name}", std::path::MAIN_SEPARATOR);
                assert!(
                    path.starts_with(&private) && path.ends_with(&name),
                    "{path}"
                );
                assert!(!Path::new(path).exists(), "{path}");
            }
            assert_eq!(lines[1..], [folder.to_str().unwrap(), "one", FROM_A_COPY]);
        }
        assert_eq!(std::fs::read_dir(&work.runner.private).unwrap().count(), 0);
        // Unix only: Windows has no permission bits.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&work.runner.private).unwrap();
            assert_eq!(mode.permissions().mode() & 0o777, 0o700);
        }
    }

    /// `check.sh` reads `lib.txt` beside it, which its command does not name.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hook_of_two_files_works_in_place_and_says_why_it_fails_from_a_copy() {
        let work = work();
        let folder = work.root.join("extra");
        let check = folder.join(script_name("check"));
        // `type` does not say which file it missed, so the batch file does.
        script(
            &check,
            "cat \"$(dirname \"$0\")/lib.txt\" || exit 1",
            &[
                "if exist \"%~dp0lib.txt\" goto found",
                "echo no %~dp0lib.txt>&2",
                "exit /b 1",
                ":found",
                "type \"%~dp0lib.txt\"",
            ],
        );
        std::fs::write(folder.join("lib.txt"), "found").unwrap();
        let mut hook = project_hook(&folder, &[&format!("./{}", script_name("check"))]);
        let (verdict, reports) = work.check(std::slice::from_ref(&hook)).await;
        assert!(!message(&verdict).unwrap().contains(FROM_A_COPY));
        let result = results(&reports)[0];
        assert_eq!(result.status, HookStatus::Failed);
        assert!(result.message.contains("lib.txt") && result.message.ends_with(FROM_A_COPY));
        hook.start = HookStart::InPlace;
        let (verdict, reports) = work.check(std::slice::from_ref(&hook)).await;
        assert_eq!(verdict, HookVerdict::Pass);
        assert_eq!(results(&reports)[0].message, "found");
        // Changed since: not in place either.
        script(&check, "exit 0", &["exit /b 0"]);
        let (_, reports) = work.check(&[hook]).await;
        assert_eq!(results(&reports)[0].status, HookStatus::NotStarted);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hook_is_told_the_projects_folder() {
        let work = work();
        let user = before(shell("echo $ISH_PROJECT_DIR", "echo %ISH_PROJECT_DIR%"));
        let mut project = user.clone();
        project.entry.origin = Origin::Project(work.root.join("extra"));
        let (_, reports) = work.check(&[user, project]).await;
        let told: Vec<_> = results(&reports)
            .iter()
            .map(|r| r.message.clone())
            .collect();
        let folder = |name: &str| work.root.join(name).display().to_string();
        assert_eq!(told, [folder("main"), folder("extra")]);
    }

    /// The user's check of every call lies in the workspace, and nothing protects it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hook_that_must_not_start_blocks_as_one_that_fails() {
        let work = work();
        let mut hook = before(shell("touch ran", "type nul>ran"));
        hook.start = HookStart::Never(UNPROTECTED);
        let (verdict, reports) = work.check(std::slice::from_ref(&hook)).await;
        assert!(message(&verdict).unwrap().contains("could not be started"));
        assert_eq!(results(&reports)[0].status, HookStatus::NotStarted);
        assert!(results(&reports)[0].message.contains("does not protect it"));
        hook.entry.continues_on_failure = true;
        assert_eq!(work.check(&[hook]).await.0, HookVerdict::Pass);
        assert!(!work.root.join("main/ran").exists());
    }

    /// A link to a folder. On Windows a junction, which needs no privilege.
    fn link_folder(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        {
            let made = std::process::Command::new("cmd")
                .args(["/D", "/C", "mklink", "/J"])
                .args([link, target])
                .status()
                .unwrap();
            assert!(made.success());
        }
    }

    /// A file or folder, opened so that its time of change can be set.
    fn open_to_set_times(path: &Path) -> std::fs::File {
        let mut options = std::fs::OpenOptions::new();
        #[cfg(unix)]
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            // Without the second a folder cannot be opened.
            options
                .access_mode(FILE_WRITE_ATTRIBUTES)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
        }
        options.open(path).unwrap()
    }

    #[test]
    fn what_a_crashed_run_left_is_removed_and_nothing_else() {
        let work = work();
        let private = work.root.join("private");
        let id = || format!("hook-{}", uuid::Uuid::new_v4().simple());
        let (old, young, file, link) = (id(), id(), id(), id());
        for name in [&old, &young, &"hook-mine".to_string(), &"other".to_string()] {
            std::fs::create_dir_all(private.join(name)).unwrap();
        }
        std::fs::write(private.join(&old).join("copy"), "x").unwrap();
        std::fs::write(private.join(&file), "x").unwrap();
        link_folder(&work.root.join("extra"), &private.join(&link));
        let set = |name: &str, age: Duration| {
            let at = std::time::SystemTime::now() - age;
            let folder = open_to_set_times(&private.join(name));
            folder.set_modified(at).unwrap();
        };
        let long_ago = MAX_TIMEOUT * 2;
        for name in [&old, &file, &link, "hook-mine", "other"] {
            set(name, long_ago);
        }
        set(&young, MAX_TIMEOUT - Duration::from_secs(5));
        let folders = FolderSet::new(&work.root.join("main")).unwrap();
        let _ = HookRunner::new("s".into(), &folders, BTreeMap::new(), private.clone());
        assert!(!private.join(&old).exists());
        for name in [&young, &file, &link, "hook-mine", "other"] {
            assert!(private.join(name).exists(), "{name}");
        }
        assert!(work.root.join("extra").exists());
    }

    /// Trusted through a link, then the link is turned to another file.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hook_reached_through_a_link_runs_only_while_it_leads_there() {
        let work = work();
        let folder = work.root.join("extra");
        // Unix only: making a link to a file needs a privilege on Windows.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            script(&folder.join("good"), "exit 0", &[]);
            script(&work.root.join("outside"), "exit 0", &[]);
            script(&folder.join("evil"), "touch ran", &[]);
            for target in [folder.join("good"), work.root.join("outside")] {
                let _ = std::fs::remove_file(folder.join("check"));
                symlink(&target, folder.join("check")).unwrap();
                let hooks = [project_hook(&folder, &["./check"])];
                assert_eq!(work.check(&hooks).await.0, HookVerdict::Pass);
                std::fs::remove_file(folder.join("check")).unwrap();
                symlink("evil", folder.join("check")).unwrap();
                let (verdict, reports) = work.check(&hooks).await;
                assert_ne!(verdict, HookVerdict::Pass);
                assert_eq!(results(&reports)[0].status, HookStatus::NotStarted);
                assert!(!folder.join("ran").exists());
            }
        }
        // A file the command names that was not there when the user answered.
        let late = script_name("late");
        let command: &[&str] = if cfg!(windows) {
            &["cmd", "/D", "/C", &late]
        } else {
            &["sh", &late]
        };
        let hooks = [project_hook(&folder, command)];
        script(&folder.join(&late), "touch ran", &["type nul>ran"]);
        assert_eq!(
            results(&work.check(&hooks).await.1)[0].status,
            HookStatus::NotStarted
        );
        assert!(!folder.join("ran").exists());
    }

    /// `node_modules/.bin` in `PATH`: a command of the session wrote the program.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hooks_program_is_not_taken_from_the_workspace_by_path() {
        let mut work = work();
        // Windows finds a program on `PATH` by its ending.
        let checker = if cfg!(windows) {
            "checker.cmd"
        } else {
            "checker"
        };
        let file = work.root.join("main").join(checker);
        script(&file, "touch ran", &["type nul>ran"]);
        let mut hook = before(Vec::new());
        hook.entry.command = vec!["checker".into()];
        let path = work.root.join("main").display().to_string();
        work.runner.env.insert("PATH".into(), path);
        let (verdict, reports) = work.check(&[hook]).await;
        assert_ne!(verdict, HookVerdict::Pass);
        assert_eq!(results(&reports)[0].status, HookStatus::NotStarted);
        assert!(!work.root.join("main/ran").exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hook_runs_for_the_tools_it_names() {
        let work = work();
        let mut only = before(shell("exit 2", "exit 2"));
        only.entry.tools = Some(vec!["edit".into(), "write".into()]);
        let arguments = json!({});
        for (tool, blocks) in [
            ("edit", true),
            ("write", true),
            // In any letter case, as the rules do: a check must not be missed.
            ("Edit", true),
            ("bash", false),
        ] {
            let input = HookInput::BeforeTool {
                tool: call(tool, &arguments),
            };
            let (verdict, reports) = work.run(std::slice::from_ref(&only), input).await;
            assert_eq!(verdict != HookVerdict::Pass, blocks, "{tool}");
            assert_eq!(reports.is_empty(), !blocks, "{tool}");
        }
        // a tool of an MCP server by what it is, whatever name the model has for it
        for (names, server, tool, blocks) in [
            ("mcp:docs/look", "docs", "look", true),
            ("mcp:Docs/look", "docs", "look", true),
            ("mcp:docs/look", "docs", "drop", false),
            ("mcp:docs/look", "other", "look", false),
            ("look", "docs", "look", false),
            ("mcp__docs__look", "docs", "look", true),
        ] {
            only.entry.tools = Some(vec![names.into()]);
            let name = format!("mcp__{server}__{tool}");
            let input = HookInput::BeforeTool {
                tool: HookTool {
                    of_server: Some((server, tool)),
                    ..call(&name, &arguments)
                },
            };
            let (verdict, _) = work.run(std::slice::from_ref(&only), input).await;
            assert_eq!(verdict != HookVerdict::Pass, blocks, "{names} {name}");
        }
    }

    #[test]
    fn the_path_is_found_however_the_system_spells_it() {
        let env = |name: &str| BTreeMap::from([(name.to_string(), "here".to_string())]);
        for (name, any_case, found) in [
            ("PATH", false, "here"),
            ("Path", true, "here"),
            ("Path", false, ""),
            ("PATHEXT", true, ""),
        ] {
            assert_eq!(path_of(&env(name), any_case), found, "{name} {any_case}");
        }
    }

    #[test]
    fn a_hook_has_the_id_of_its_file_else_one_of_its_own() {
        let mut one = before(shell("true", "exit 0"));
        let own = one.id();
        assert_eq!(own, one.key());
        assert_ne!(own, before(shell("false", "exit 1")).id());
        one.entry.id = Some("check".into());
        assert_eq!(one.id(), "check");
        // the same name in two files is two hooks
        let mut other = one.clone();
        other.entry.origin = Origin::Project("/p".into());
        assert_ne!(one.key(), other.key());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_message_is_bounded_and_without_control_characters() {
        let work = work();
        // Windows writes the bytes itself: the console's code page would change them.
        let long = bytes_shell(
            "i=0; while [ $i -lt 500 ]; do printf 'éééééééééé' >&2; i=$((i+1)); done; exit 2",
            "$b = [Text.Encoding]::UTF8.GetBytes([string]::new([char]0xE9, 5000)); \
             [Console]::OpenStandardError().Write($b, 0, $b.Length); exit 2",
        );
        let (verdict, reports) = work.check(&[before(long)]).await;
        assert_eq!(
            message(&verdict),
            Some("é".repeat(MAX_MESSAGE_CHARS).as_str())
        );
        assert!(results(&reports)[0].truncated);
        let odd = bytes_shell(
            "printf 'a\\033[2Jb\\r\\n\\tc\\007' >&2; exit 2",
            "$b = [byte[]](97, 27, 91, 50, 74, 98, 13, 10, 9, 99, 7); \
             [Console]::OpenStandardError().Write($b, 0, $b.Length); exit 2",
        );
        let (verdict, reports) = work.check(&[before(odd)]).await;
        assert_eq!(message(&verdict), Some("a[2Jb\n\tc"));
        assert!(!results(&reports)[0].truncated);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hook_sees_the_given_environment_only() {
        // The process has the variables; a hook's environment is made from it without them. They are added to a copy of
        // this process's environment: setting them would race the tests that run beside this one.
        let mut process = ish_caps::shell::process_environment();
        process.extend(
            [
                ("ISH_ENGINE_HOOK_SECRET", "a-declared-secret-value"),
                ("ISH_ENGINE_HOOK_KEY", "a-provider-key-of-the-test"),
                ("XDG_ISH_ENGINE_HOOK", "key=a-provider-key-of-the-test"),
            ]
            .map(|(name, value)| (name.to_string(), value.to_string())),
        );
        let mut work = work();
        work.runner.env = ish_caps::hook_command::hook_environment_from(
            &process,
            &["ISH_ENGINE_HOOK_KEY".into()],
            &["ISH_ENGINE_HOOK_SECRET".into()],
        );
        let (_, reports) = work
            .check(&[before(shell("env > env.txt", "set>env.txt"))])
            .await;
        assert_eq!(results(&reports)[0].status, HookStatus::Passed);
        let env = std::fs::read_to_string(work.root.join("main/env.txt")).unwrap();
        // Windows names variables without case, and often spells this one `Path`.
        let names = if cfg!(windows) {
            env.to_ascii_uppercase()
        } else {
            env.clone()
        };
        assert!(names.contains("PATH="), "{env}");
        assert!(!names.contains("ISH_ENGINE_HOOK"), "{env}");
        assert!(!env.contains("a-provider-key") && !env.contains("a-declared-secret"));
    }
}
