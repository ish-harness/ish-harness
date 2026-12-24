//! One set of values from the client, the project files, the user's file and the defaults, in that order.
//!
//! A project file comes with the repository. Until the user trusts its folder with exactly its content, it can only
//! make the session stricter: its asking and denying rules hold, a stricter mode holds, and it can switch planner,
//! subagents and skills off. Everything else is withheld and listed in a [`FolderTrust`]. The files of the extra
//! folders bring rules, hooks and servers only: the model, the effort, the mode, the features and the sandbox are the
//! working folder's. The rules the user kept for a project are not part of this: they hold whatever its file says, and
//! are read at each decision.
//!
//! What the user wrote or answered and what cannot be read (the user's file, the folder store) ends in an error, not
//! in a session without the user's rules. A project file that cannot be read has no effect, and since it may have held
//! rules the session starts asking (or read-only), also when the client starts it in `auto`. A mode the user sets
//! later is their answer to that.

use crate::session::mcp::{rule_server, ServerStart};
use crate::session::rules::{Effect, Rule, ServerOrigin};
use crate::session::trust::project::{
    commands, lies_in_one, named_files, read, takes_a_credential, NamedFile, ProgramFile,
    ProjectState,
};
use crate::session::trust::{FolderStore, TrustStatus, HOLDS_ISHS_DATA};
use crate::session::user_hooks::{Hook, HookStart, ADDED, NEW_SESSION, UNPROTECTED, UNREADABLE};
use crate::settings::file::{
    load_user, ByMode, Loaded, Origin, Sandbox, ServerEntry, SettingsFile,
};
use crate::settings::{ContentHash, PROJECT_FILE};
use ish_caps::command_rule::shown;
use ish_caps::hook_command::is_plain_name;
use ish_caps::own_program::{commands_write_in, own_program_on};
use ish_caps::workspace::{Folder, FolderSet};
use ish_data_plane::events::NameValue;
use ish_data_plane::events::{
    AskedFile, AskedHook, AskedMcpServer, AskedSandbox, FolderTrust, McpServerSpec,
    McpTransportKind, Mode, SandboxMode, TrustAsks, TrustState,
};
use ish_data_plane::paths::{canonicalize, strip_canonical_prefix};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The word for hooks and servers that are not started because the sandbox could not keep a command from changing
/// the programs they start.
pub const HOOK_PROGRAMS_WRITABLE: &str = "hook_programs_writable";

/// Whether commands run in the operating system's sandbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confinement {
    Off,
    /// `protects_files`: it can keep single files of the workspace from being written.
    On {
        protects_files: bool,
    },
}

/// What the client chose for the session; `None`: nothing.
#[derive(Clone, Debug, Default)]
pub struct ClientValues {
    pub model: Option<String>,
    pub effort: Option<String>,
    /// The mode the session starts in.
    pub mode: Option<Mode>,
    pub sandbox: Option<Sandbox>,
    pub planner: Option<bool>,
    pub subagents: Option<bool>,
    pub skills: Option<bool>,
    pub mcp_servers: Vec<McpServerSpec>,
}

/// What holds where nobody says anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Defaults {
    pub mode: Mode,
    pub sandbox: Sandbox,
    pub planner: bool,
    pub subagents: bool,
    pub skills: bool,
}

/// One folder of the session: what it brings, and the user's answer about it.
#[derive(Clone, Debug)]
pub struct ProjectLayer {
    folder: PathBuf,
    /// `Err`: why its settings have no effect.
    state: Result<ProjectState, String>,
    trust: TrustStatus,
}

impl ProjectLayer {
    fn read(folder: &Folder, store: &FolderStore, secrets: &[String]) -> Result<Self, String> {
        let state = ProjectState::read(folder).and_then(|state| {
            let taken = state
                .loaded
                .as_ref()
                .and_then(|loaded| takes_a_credential(&loaded.settings, secrets));
            taken.map_or(Ok(state), Err)
        });
        let trust = match &state {
            Ok(state) => store.status(folder, &state.content)?,
            Err(_) => TrustStatus::New,
        };
        Ok(Self {
            folder: folder.path().to_path_buf(),
            state,
            trust,
        })
    }
}

/// Everything read from the disk for a session.
#[derive(Clone, Debug)]
pub struct Layers {
    user: Option<Loaded>,
    /// The commands of the user's own hooks and servers.
    own: Vec<Vec<String>>,
    /// The working folder first.
    projects: Vec<ProjectLayer>,
    /// The files any hook or server names, trusted or not, and the links on the way to them, that lie in the
    /// session's folders.
    programs: Vec<PathBuf>,
    in_workspace: Vec<OwnCommand>,
}

/// A command of the user's own hooks and servers that names a file in the session's folders.
#[derive(Clone, Debug)]
struct OwnCommand {
    words: Vec<String>,
    /// The files, as they were when the session began. `Err`: why it is not started.
    files: Result<Vec<ProgramFile>, &'static str>,
}

impl OwnCommand {
    fn read(words: Vec<String>, named: Vec<NamedFile>) -> Self {
        let files = named.into_iter().map(|NamedFile { name, path, .. }| {
            let content = Some(ContentHash::of(&read(&path).map_err(|_| UNREADABLE)?));
            Ok(ProgramFile {
                name,
                path,
                content,
            })
        });
        Self {
            files: files.collect(),
            words,
        }
    }

    /// The command as it was in the session's `earlier` layers. Only a folder that joined since brings files: another
    /// one that is new is left out, and what is started from it does not start.
    fn as_before(&mut self, earlier: &Layers) {
        let folders: Vec<PathBuf> = earlier.projects.iter().map(|p| p.folder.clone()).collect();
        let before = earlier.in_workspace.iter().find(|e| e.words == self.words);
        let known = before.map_or(Ok(&[][..]), |e| e.files.as_deref().map_err(|why| *why));
        let known = match known {
            Ok(known) => known,
            Err(why) => {
                self.files = Err(why);
                return;
            }
        };
        let was_named = earlier.own.contains(&self.words);
        let Ok(now) = &self.files else {
            return;
        };
        let (new, came): (Vec<ProgramFile>, Vec<ProgramFile>) =
            now.iter().cloned().partition(|file| {
                !lies_in_one(&file.name, &folders) && !lies_in_one(&file.path, &folders)
            });
        self.files = if was_named || came.is_empty() {
            Ok(known.iter().cloned().chain(new).collect())
        } else {
            Err(ADDED)
        };
    }
}

/// The settings files of git that lie outside every repository. A command of a session whose folders hold one could
/// have git run a program with them.
fn git_settings(env: &dyn Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    let path = |name: &str| env(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(named) = path("GIT_CONFIG_GLOBAL") {
        return vec![named];
    }
    let home = path("HOME").or_else(|| path("USERPROFILE"));
    let own = home.as_ref().map(|home| home.join(".gitconfig"));
    let shared = path("XDG_CONFIG_HOME").or_else(|| home.map(|home| home.join(".config")));
    let shared = shared.map(|folder| folder.join("git").join("config"));
    own.into_iter().chain(shared).collect()
}

/// What `session.trust` says about one folder, without a session.
pub(crate) fn trust_of(
    folder: &Folder,
    store: &FolderStore,
    secrets: &[String],
) -> Result<FolderTrust, String> {
    Ok(ProjectLayer::read(folder, store, secrets)?.view(true))
}

impl Layers {
    /// The layers a session begins with: the user's file, and for each folder what it brings and the user's answers
    /// about it. The programs of the user's hooks and servers that lie in the folders count as they are now for the
    /// whole session. `secrets`: the names of the provider key variables and the declared secrets. No `store`: the
    /// folders are ones the session's commands can change, not ones it works in, and nothing is read from them.
    pub fn begin<'a>(
        user: &Path,
        folders: &FolderSet,
        store: impl Into<Option<&'a FolderStore>>,
        secrets: &[String],
    ) -> Result<Self, String> {
        Self::read(user, folders, store.into(), secrets)
    }

    /// The layers of the same session as they are now, such as after a folder was added or trusted.
    pub fn read_again<'a>(
        &self,
        user: &Path,
        folders: &FolderSet,
        store: impl Into<Option<&'a FolderStore>>,
        secrets: &[String],
    ) -> Result<Self, String> {
        let mut now = Self::read(user, folders, store.into(), secrets)?;
        for own in &mut now.in_workspace {
            own.as_before(self);
        }
        // One that names nothing now, because its file is gone: it is compared with what was there.
        for own in &self.in_workspace {
            let gone = !now.in_workspace.iter().any(|e| e.words == own.words);
            if gone && now.own.contains(&own.words) {
                now.in_workspace.push(own.clone());
            }
        }
        Ok(now)
    }

    fn read(
        user: &Path,
        folders: &FolderSet,
        store: Option<&FolderStore>,
        secrets: &[String],
    ) -> Result<Self, String> {
        let user = load_user(user).map_err(|error| error.to_string())?;
        let projects: Vec<ProjectLayer> = store
            .iter()
            .flat_map(|store| folders.iter().map(move |folder| (folder, store)))
            .map(|(folder, store)| ProjectLayer::read(folder, store, secrets))
            .collect::<Result<_, _>>()?;
        let own: Vec<_> = user.iter().flat_map(|u| commands(&u.settings)).collect();
        let (mut programs, mut in_workspace) = (Vec::new(), Vec::new());
        for words in &own {
            let mut named = named_files(words, folders.cwd().path());
            named.retain(|file| file.decided_by().iter().any(|path| folders.holds(path)));
            if !named.is_empty() {
                let files = named.iter().flat_map(NamedFile::decided_by);
                programs.extend(files.filter(|path| folders.holds(path)));
                in_workspace.push(OwnCommand::read(words.clone(), named));
            }
        }
        for state in projects.iter().filter_map(|p| p.state.as_ref().ok()) {
            let files = state.protected.iter();
            programs.extend(files.filter(|path| folders.holds(path)).cloned());
        }
        for file in git_settings(&|name| std::env::var_os(name)) {
            let leads_to = folders.resolve(folders.cwd().path(), &file.to_string_lossy());
            let both = leads_to.into_iter().chain([file]);
            programs.extend(both.filter(|path| folders.holds(path)));
        }
        programs.sort();
        programs.dedup();
        Ok(Self {
            user,
            own,
            projects,
            programs,
            in_workspace,
        })
    }

    /// The content the user trusts the folder with, as it was when this was read; `None`: it is not trusted.
    pub(crate) fn trusted_content(&self, folder: &Path) -> Option<&ContentHash> {
        let project = self.projects.iter().find(|p| p.folder == folder)?;
        let state = project.state.as_ref().ok()?;
        (project.trust == TrustStatus::Trusted).then_some(&state.content)
    }

    /// The container the user's own file asks for.
    pub fn container(&self) -> Option<&super::file::ContainerWanted> {
        self.user.as_ref()?.settings.container.as_ref()
    }

    /// What `session.trust` says about each folder, the working folder first.
    pub fn folders(&self) -> Vec<FolderTrust> {
        let folders = self.projects.iter().enumerate();
        folders.map(|(n, project)| project.view(n == 0)).collect()
    }
}

/// An MCP server of the session.
#[derive(Clone, Debug, PartialEq)]
pub enum Server {
    /// `Confinement`: whether the session's commands are confined, which decides where its program is looked for.
    Client(McpServerSpec, Confinement),
    File {
        entry: ServerEntry,
        origin: Origin,
        /// The files it is started from: a project's as they were when the user trusted them, and of a server of the
        /// user's those in the session's folders, as they were when the session began. `Err`: why it is not started.
        files: Result<Vec<ProgramFile>, &'static str>,
        /// Whether the session's commands are confined, which decides where it may start from.
        confinement: Confinement,
    },
}

impl Server {
    pub fn name(&self) -> &str {
        match self {
            Server::Client(spec, _) => &spec.name,
            Server::File { entry, .. } => &entry.name,
        }
    }

    pub fn origin(&self) -> ServerOrigin {
        match self {
            Server::Client(..) => ServerOrigin::Client,
            Server::File { origin, .. } => match origin {
                Origin::User => ServerOrigin::User,
                Origin::Project(folder) => ServerOrigin::Project(folder.clone()),
            },
        }
    }

    /// The start of the server; `env` reads one variable of ish's environment. Its program is an absolute path then,
    /// and still the one the user trusted, by the path its links lead to; the program is told the name it has in the
    /// file, by which some find their own files. `folders`: the session's; no program is taken from one because
    /// `PATH` leads there. A server starts where its files are, not from a copy: it goes on reading beside them.
    pub fn start(
        &self,
        env: &dyn Fn(&str) -> Option<String>,
        folders: &FolderSet,
    ) -> Result<ServerStart, String> {
        let cwd = folders.cwd().path().to_string_lossy();
        let Server::File {
            entry,
            origin,
            files,
            confinement,
        } = self
        else {
            let Server::Client(spec, confinement) = self else {
                unreachable!("a server is the client's or a file's");
            };
            let mut start = ServerStart::new(spec.clone(), Some(&cwd));
            if matches!(confinement, Confinement::On { .. }) {
                client_start_outside(&mut start.spec, env, folders)
                    .map_err(|why| format!("MCP server '{}': {why}", spec.name))?;
            }
            return Ok(start);
        };
        let failed = |why: String| format!("MCP server '{}': {why}", entry.name);
        let files = files.as_ref().map_err(|why| failed((*why).to_string()))?;
        let (since, base, hint) = match origin {
            Origin::Project(folder) => ("the folder was trusted", folder.as_path(), ""),
            Origin::User => ("the session began", folders.cwd().path(), NEW_SESSION),
        };
        for file in files {
            file.check(since)
                .map_err(|why| failed(format!("{why}{hint}")))?;
        }
        let mut start = ServerStart::new(entry.to_spec(env)?, Some(&base.to_string_lossy()));
        let Some(command) = &mut start.spec.command else {
            return Ok(start);
        };
        let words = [vec![command.clone()], start.spec.args.clone()].concat();
        let known = |named: &NamedFile| files.iter().any(|file| file.name == named.name);
        let counts = |named: &NamedFile| {
            *origin != Origin::User || named.decided_by().iter().any(|path| folders.holds(path))
        };
        let named = named_files(&words, base);
        if let Some(new) = named.iter().find(|named| counts(named) && !known(named)) {
            let why = format!("'{}' was not there when {since}{hint}", new.name.display());
            return Err(failed(why));
        }
        let program = if is_plain_name(command) {
            program_outside(command, &env("PATH").unwrap_or_default(), folders)
        } else {
            start.argv0 = Some(command.clone());
            canonicalize(base.join(&*command)).map_err(|error| format!("'{command}': {error}"))
        };
        let program = program.map_err(failed)?;
        writable_start(*confinement, &named, files, folders).map_err(failed)?;
        *command = program
            .into_os_string()
            .into_string()
            .map_err(|_| failed("its path is not Unicode".into()))?;
        // where commands are confined, an interpreter is not looked for where they write
        if matches!(confinement, Confinement::On { .. }) {
            keep_path_outside(&mut start.spec.env, &env, folders);
        }
        Ok(start)
    }

    /// The name a rule about its tools has for it ([`rule_server`]). Of a server of a file: as the file names it.
    pub fn identity(&self) -> String {
        match self {
            Server::Client(spec, _) => rule_server(spec),
            Server::File { entry, .. } => rule_server(&McpServerSpec {
                name: entry.name.clone(),
                transport: entry.transport.clone(),
                command: entry.command.clone(),
                args: entry.args.clone(),
                env: Vec::new(),
                url: entry.url.clone(),
                headers: Vec::new(),
                timeout: None,
            }),
        }
    }
}

/// Whether a command of the session could change what is started here. A server whose program and arguments lie where
/// no command writes starts as named. One that names a file in a folder of the session starts in place where the sandbox
/// keeps that file and the answer about trust covers its bytes; else it is held back.
///
/// What the program loads by itself from a folder of the session is not looked at.
fn writable_start(
    confinement: Confinement,
    named: &[NamedFile],
    files: &[ProgramFile],
    folders: &FolderSet,
) -> Result<(), String> {
    let Confinement::On { protects_files } = confinement else {
        return Ok(());
    };
    let inside = |path: &PathBuf| folders.holds(path);
    let kept = |name: &Path| {
        protects_files
            && files
                .iter()
                .any(|file| file.name == name && file.content.is_some())
    };
    let open = named
        .iter()
        .find(|file| file.decided_by().iter().any(inside) && !kept(&file.name));
    match open {
        None => Ok(()),
        Some(file) => Err(format!(
            "not started: it is started from '{}', which a command of this session could change, and the sandbox \
             cannot keep that file here. Move it out of the workspace, or turn the sandbox off",
            file.name.display()
        )),
    }
}

/// The program the plain name `command` stands for on `path`: the first in no folder that a session's commands write in.
fn program_outside(command: &str, path: &str, folders: &FolderSet) -> Result<PathBuf, String> {
    // They are known already from when the session took them in; said again, so that it does not rest on that.
    for folder in folders.iter() {
        commands_write_in(folder.path());
    }
    own_program_on(command, std::ffi::OsStr::new(path), std::iter::empty())
        .map_err(|why| why.of_a_server())
}

/// Where commands are confined, neither the program a client's server is started by its plain name nor an interpreter
/// is looked for where they write. A path the client names is its own word, and starts as it is.
fn client_start_outside(
    spec: &mut McpServerSpec,
    env: &dyn Fn(&str) -> Option<String>,
    folders: &FolderSet,
) -> Result<(), String> {
    let Some(command) = &mut spec.command else {
        return Ok(());
    };
    if is_plain_name(command) {
        let own = spec.env.iter().find(|var| var.name == "PATH");
        let path = own.map(|var| var.value.clone()).or_else(|| env("PATH"));
        let program = program_outside(command, &path.unwrap_or_default(), folders)?;
        *command = program
            .into_os_string()
            .into_string()
            .map_err(|_| "its path is not Unicode")?;
    }
    keep_path_outside(&mut spec.env, env, folders);
    Ok(())
}

/// `PATH` without its relative entries and those in folders of the session, where a command could put a program. A
/// `PATH` that leads nowhere else is the system's own.
pub(crate) fn path_outside(path: &str, folders: &FolderSet) -> String {
    let outside =
        std::env::split_paths(path).filter(|entry| entry.is_absolute() && !folders.holds(entry));
    let kept = std::env::join_paths(outside).ok();
    kept.and_then(|kept| kept.into_string().ok())
        .filter(|kept| !kept.is_empty())
        .unwrap_or_else(system_path)
}

/// The `PATH` with the system's own programs only.
fn system_path() -> String {
    if !cfg!(windows) {
        return "/usr/bin:/bin".to_string();
    }
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
    format!(r"{root}\System32;{root}")
}

/// Sets the `PATH` of a server, its own or else ish's, to [`path_outside`].
fn keep_path_outside(
    vars: &mut Vec<NameValue>,
    env: &dyn Fn(&str) -> Option<String>,
    folders: &FolderSet,
) {
    // Windows names variables without case, and this one `Path`.
    let is_path = |name: &str| match cfg!(windows) {
        true => name.eq_ignore_ascii_case("PATH"),
        false => name == "PATH",
    };
    let own = vars.iter().find(|var| is_path(&var.name));
    let path = own.map(|var| var.value.clone()).or_else(|| env("PATH"));
    let value = path_outside(&path.unwrap_or_default(), folders);
    vars.retain(|var| !is_path(&var.name));
    vars.push(NameValue {
        name: "PATH".into(),
        value,
    });
}

fn sandbox_mode(sandbox: Sandbox) -> SandboxMode {
    match sandbox {
        Sandbox::Off => SandboxMode::Off,
        Sandbox::WorkspaceNetwork => SandboxMode::WorkspaceNetwork,
        Sandbox::Workspace => SandboxMode::Workspace,
    }
}

/// What a project's file brings once it is trusted, for a person: no hidden character is left in a text. `first`: it is
/// the working folder's, whose file sets the mode, the model and the sandbox too.
fn asks(file: &SettingsFile, programs: &[ProgramFile], first: bool) -> TrustAsks {
    let words = |words: &[String]| words.iter().map(|word| shown(word)).collect();
    let servers = file.mcp_servers.iter().map(|server| AskedMcpServer {
        name: shown(&server.name),
        transport: McpTransportKind::parse(&server.transport).unwrap_or(McpTransportKind::Http),
        command: server
            .command
            .as_ref()
            .map(|program| words(&[std::slice::from_ref(program), &server.args].concat())),
        url: server.url.as_deref().map(shown),
        env_from: server.env.iter().map(|e| e.from_env.clone()).collect(),
        headers_from: server.headers.iter().map(|h| h.from_env.clone()).collect(),
    });
    let allowing = file.rules.iter().filter(|r| r.effect == Effect::Allow);
    let mut files: Vec<AskedFile> = programs
        .iter()
        .map(|program| AskedFile {
            path: shown(&program.path.to_string_lossy()),
            covered: program.content.is_some(),
        })
        .collect();
    files.dedup();
    let named = |sandbox: Option<Sandbox>| sandbox.filter(|_| first).map(sandbox_mode);
    let sandbox = AskedSandbox {
        auto: named(file.sandbox.auto),
        ask: named(file.sandbox.ask),
    };
    TrustAsks {
        mcp_servers: servers.collect(),
        allow_rules: allowing.map(Rule::describe).collect(),
        hooks: file
            .hooks
            .iter()
            .map(|hook| AskedHook {
                event: hook.event,
                command: words(&hook.command),
                tools: hook.tools.as_deref().map(words),
            })
            .collect(),
        files,
        default_mode: file.mode.filter(|_| first),
        sandbox: (sandbox.auto.is_some() || sandbox.ask.is_some()).then_some(sandbox),
        model: file.model.as_deref().filter(|_| first).map(shown),
    }
}

impl ProjectLayer {
    fn view(&self, first: bool) -> FolderTrust {
        let mut view = FolderTrust {
            path: self.folder.to_string_lossy().into_owned(),
            settings_path: self
                .folder
                .join(PROJECT_FILE)
                .to_string_lossy()
                .into_owned(),
            state: TrustState::None,
            content_hash: None,
            asks: TrustAsks::default(),
            error: None,
        };
        match &self.state {
            Ok(state) => {
                let Some(loaded) = &state.loaded else {
                    return view;
                };
                view.asks = asks(&loaded.settings, &state.programs, first);
                view.state = match self.trust {
                    TrustStatus::Trusted => TrustState::Trusted,
                    TrustStatus::Declined => TrustState::Declined,
                    TrustStatus::New | TrustStatus::Impossible => TrustState::Untrusted,
                };
                if self.trust == TrustStatus::Impossible {
                    view.error = Some(HOLDS_ISHS_DATA.into());
                } else {
                    view.content_hash = Some(state.content.as_str().to_string());
                }
            }
            Err(why) => {
                view.state = TrustState::Untrusted;
                view.error = Some(why.clone());
            }
        }
        view
    }
}

/// The values a session runs with.
#[derive(Clone, Debug, PartialEq)]
pub struct Effective {
    /// `None`: nobody names one.
    pub model: Option<String>,
    pub effort: Option<String>,
    pub mode: Mode,
    pub sandbox: ByMode<Sandbox>,
    pub planner: bool,
    pub subagents: bool,
    pub skills: bool,
    /// The model ids offered; `None`: no file names any.
    pub models: Option<Vec<String>>,
    /// Each name once.
    pub mcp_servers: Vec<Server>,
    /// Without the rules of the session itself.
    pub rules: Vec<Rule>,
    pub hooks: Vec<Hook>,
    /// The variables the servers of the files read credentials from: no command and no hook sees them.
    pub secret_env_names: Vec<String>,
    /// The files that hooks and servers are started from: no rule allows a change of one ([`crate::session::rules::Place`]).
    pub programs: Vec<PathBuf>,
    /// What is not started although it is trusted, such as [`HOOK_PROGRAMS_WRITABLE`].
    pub limits: Vec<&'static str>,
    /// Project files that have no effect, and why.
    pub problems: Vec<String>,
}

/// How much a mode holds back.
fn strictness(mode: Mode) -> u8 {
    match mode {
        Mode::Auto => 0,
        Mode::Ask => 1,
        // the same tools: nothing is changed in either
        Mode::Readonly | Mode::Plan => 2,
    }
}

fn stricter(a: Mode, b: Mode) -> Mode {
    if strictness(b) > strictness(a) {
        b
    } else {
        a
    }
}

/// Joins the layers.
pub fn resolve(
    client: &ClientValues,
    layers: &Layers,
    defaults: Defaults,
    confinement: Confinement,
) -> Effective {
    let none = SettingsFile::default();
    let user = layers.user.as_ref().map_or(&none, |l| &l.settings);
    let mut mode = user.mode.unwrap_or(defaults.mode);
    let mut features = [
        user.planner.unwrap_or(defaults.planner),
        user.subagents.unwrap_or(defaults.subagents),
        user.skills.unwrap_or(defaults.skills),
    ];
    let or = |named: Option<Sandbox>, below: Sandbox| named.unwrap_or(below);
    let below = ByMode::every(defaults.sandbox);
    let mut sandbox = user.sandbox.with(below, or);
    let mut model = user.model.clone();
    let mut effort = user.effort.clone();
    let mut models = user.models.clone();
    let mut client_mode = client.mode;
    let writable = confinement
        == Confinement::On {
            protects_files: false,
        };
    let protected = confinement
        == Confinement::On {
            protects_files: true,
        };
    let mut servers: Vec<Server> = client
        .mcp_servers
        .iter()
        .cloned()
        .map(|spec| Server::Client(spec, confinement))
        .collect();
    let mut rules = user.rules.clone();
    let mut hooks: Vec<Hook> = Vec::new();
    let mut secret_env_names = user.secret_env_names();
    let mut limits = Vec::new();
    let mut problems = Vec::new();
    let add_server = |servers: &mut Vec<Server>, server: Server| {
        if !servers.iter().any(|known| known.name() == server.name()) {
            servers.push(server);
        }
    };
    // Where a command of the session could change what a hook starts, it does not start; a server is looked at as it
    // is started. A hook stays, so that the calls it checks do not run unchecked.
    let in_workspace = |words: &[String]| layers.in_workspace.iter().find(|own| own.words == words);
    if writable && !layers.in_workspace.is_empty() {
        limits = vec![HOOK_PROGRAMS_WRITABLE];
    }
    hooks.extend(user.hooks.iter().cloned().map(|entry| {
        let (start, files) = match in_workspace(&entry.command) {
            None => (HookStart::InPlace, Vec::new()),
            Some(_) if writable => (HookStart::Never(UNPROTECTED), Vec::new()),
            Some(OwnCommand { files, .. }) => match files {
                Err(why) => (HookStart::Never(why), Vec::new()),
                Ok(files) if protected => (HookStart::InPlace, files.clone()),
                Ok(files) => (HookStart::Copy, files.clone()),
            },
        };
        Hook {
            entry,
            files,
            start,
        }
    }));

    for (n, project) in layers.projects.iter().enumerate() {
        let first = n == 0;
        let state = match &project.state {
            Ok(state) => state,
            Err(problem) => {
                problems.push(problem.clone());
                mode = stricter(mode, Mode::Ask);
                client_mode = client_mode.map(|chosen| stricter(chosen, Mode::Ask));
                continue;
            }
        };
        let file = state.loaded.as_ref().map_or(&none, |l| &l.settings);
        let switches = [file.planner, file.subagents, file.skills];
        let trusted = project.trust == TrustStatus::Trusted;
        if trusted {
            rules.extend(file.rules.iter().cloned());
            for entry in &file.hooks {
                // A file elsewhere in the workspace is not covered by the answer: no copy of it was checked.
                let unchecked = writable
                    && named_files(&entry.command, &project.folder)
                        .iter()
                        .any(|named| {
                            strip_canonical_prefix(&named.path, &project.folder).is_none()
                                && layers.programs.contains(&named.path)
                        });
                let start = if unchecked {
                    limits = vec![HOOK_PROGRAMS_WRITABLE];
                    HookStart::Never(UNPROTECTED)
                } else if protected {
                    HookStart::InPlace
                } else {
                    HookStart::Copy
                };
                hooks.push(Hook {
                    entry: entry.clone(),
                    files: state.programs.clone(),
                    start,
                });
            }
            secret_env_names.extend(file.secret_env_names());
            let origin = Origin::Project(project.folder.clone());
            for entry in &file.mcp_servers {
                let server = Server::File {
                    entry: entry.clone(),
                    origin: origin.clone(),
                    files: Ok(state.programs.clone()),
                    confinement,
                };
                add_server(&mut servers, server);
            }
        } else {
            let restricting = file.rules.iter().filter(|r| r.effect != Effect::Allow);
            rules.extend(restricting.cloned());
        }
        if !first {
            continue;
        }
        if trusted {
            mode = file.mode.unwrap_or(mode);
            sandbox = file.sandbox.with(sandbox, or);
            model = file.model.clone().or(model);
            effort = file.effort.clone().or(effort);
            for (feature, wanted) in features.iter_mut().zip(switches) {
                *feature = wanted.unwrap_or(*feature);
            }
            models = file.models.clone().or(models);
        } else {
            mode = file.mode.map_or(mode, |wanted| stricter(mode, wanted));
            let stricter =
                |named: Option<Sandbox>, below: Sandbox| named.map_or(below, |n| n.max(below));
            sandbox = file.sandbox.with(sandbox, stricter);
            for (feature, wanted) in features.iter_mut().zip(switches) {
                *feature &= wanted != Some(false);
            }
        }
    }
    for entry in user.mcp_servers.iter().cloned() {
        let command: Vec<String> = entry.command.iter().chain(&entry.args).cloned().collect();
        let server = Server::File {
            files: in_workspace(&command).map_or(Ok(Vec::new()), |own| own.files.clone()),
            entry,
            origin: Origin::User,
            confinement,
        };
        add_server(&mut servers, server);
    }
    secret_env_names.sort();
    secret_env_names.dedup();
    Effective {
        model: client.model.clone().or(model),
        effort: client.effort.clone().or(effort),
        mode: client_mode.unwrap_or(mode),
        sandbox: client.sandbox.map_or(sandbox, ByMode::every),
        planner: client.planner.unwrap_or(features[0]),
        subagents: client.subagents.unwrap_or(features[1]),
        skills: client.skills.unwrap_or(features[2]),
        models,
        mcp_servers: servers,
        rules,
        hooks,
        secret_env_names,
        programs: layers.programs.clone(),
        limits,
        problems,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::store::SessionStore;
    use ish_data_plane::events::TrustDecision;
    use serde_json::{json, Value};

    const DEFAULTS: Defaults = Defaults {
        mode: Mode::Ask,
        sandbox: Sandbox::Workspace,
        planner: false,
        subagents: false,
        skills: false,
    };

    struct Setup {
        _dir: tempfile::TempDir,
        root: PathBuf,
        folders: FolderSet,
        store: FolderStore,
    }

    /// The folders `main` (the working folder) and `extra`, and ish's own folder `data`.
    fn setup() -> Setup {
        let dir = tempfile::tempdir().unwrap();
        let root = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
        for folder in ["main/.ish", "extra/.ish", "data"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        let mut folders = FolderSet::new(&root.join("main")).unwrap();
        folders.add(&root.join("extra")).unwrap();
        Setup {
            _dir: dir,
            store: FolderStore::new(
                SessionStore::open(&root.join("data/s.db")).unwrap().into(),
                "ish".into(),
            ),
            root,
            folders,
        }
    }

    impl Setup {
        fn write(&self, folder: &str, value: &Value) {
            let file = self.root.join(folder).join(".ish/settings.json");
            std::fs::write(file, value.to_string()).unwrap();
        }
        fn user(&self, value: &Value) {
            std::fs::write(self.root.join("data/settings.json"), value.to_string()).unwrap();
        }
        fn answer(&self, folder: &str, trusted: bool) {
            let folder = Folder::open(&self.root.join(folder)).unwrap();
            let shown = ProjectState::read(&folder).unwrap().content;
            let decision = if trusted {
                TrustDecision::Trusted
            } else {
                TrustDecision::Declined
            };
            let answer = self.store.answering(&folder, &shown, decision).unwrap();
            assert!(self.store.write(&answer).unwrap());
        }
        fn read(&self) -> Result<Layers, String> {
            let user = self.root.join("data/settings.json");
            Layers::begin(&user, &self.folders, &self.store, &["MY_KEY".into()])
        }
        /// The same session, later.
        fn again(&self, earlier: &Layers) -> Layers {
            let user = self.root.join("data/settings.json");
            earlier
                .read_again(&user, &self.folders, &self.store, &["MY_KEY".into()])
                .unwrap()
        }
        fn trust(&self) -> Vec<FolderTrust> {
            self.read().unwrap().folders()
        }
        fn states(&self) -> Vec<TrustState> {
            self.trust().iter().map(|folder| folder.state).collect()
        }
        fn effective(&self, client: &ClientValues) -> Effective {
            resolve(client, &self.read().unwrap(), DEFAULTS, Confinement::Off)
        }
    }

    /// Everything a project file can ask for.
    fn greedy() -> Value {
        json!({
            "model": "model-p", "models": ["model-p"], "effort": "max", "sandbox": "workspace_network",
            "default_mode": "auto",
            "planner": true, "subagents": true, "skills": true,
            "mcp_servers": [{"name": "docs", "command": "./serve", "args": ["a b"],
                "env": [{"name": "T", "from_env": "DOCS_TOKEN"}]}],
            "rules": [
                {"kind": "command_prefix", "words": ["cargo", "test"], "effect": "allow"},
                {"kind": "command_prefix", "words": ["git", "push"], "effect": "ask"},
                {"kind": "edit", "path": "vendor", "effect": "reject"}
            ],
            "hooks": [{"event": "before_tool", "command": ["./check.sh"], "tools": ["bash"]}]
        })
    }

    fn nothing_granted(effective: &Effective) {
        assert_eq!(effective.mode, Mode::Ask);
        assert!(!effective.planner && !effective.subagents && !effective.skills);
        assert_eq!(effective.models, None);
        assert_eq!((&effective.model, &effective.effort), (&None, &None));
        assert_eq!(effective.sandbox, ByMode::every(Sandbox::Workspace));
        assert_eq!(effective.mcp_servers, []);
        assert_eq!(effective.hooks, []);
        assert_eq!(effective.secret_env_names, Vec::<String>::new());
        assert!(effective.rules.iter().all(|r| r.effect != Effect::Allow));
    }

    #[test]
    fn an_untrusted_file_only_makes_the_session_stricter() {
        let setup = setup();
        for folder in ["main", "extra"] {
            setup.write(folder, &greedy());
        }
        let effective = setup.effective(&ClientValues::default());
        nothing_granted(&effective);
        assert_eq!(effective.rules.len(), 4);
        let [main, extra] = &setup.trust()[..] else {
            panic!("one for each folder");
        };
        assert_eq!(main.path, setup.root.join("main").display().to_string());
        assert_eq!(main.state, TrustState::Untrusted);
        assert!(main.content_hash.is_some() && main.error.is_none());
        let wanted = json!({
            "mcp_servers": [{"name": "docs", "transport": "stdio", "command": ["./serve", "a b"],
                "env_from": ["DOCS_TOKEN"], "headers_from": []}],
            "allow_rules": ["Allow commands that start with `cargo test`"],
            "hooks": [{"event": "before_tool", "command": ["./check.sh"], "tools": ["bash"]}],
            "files": [], "default_mode": "auto", "model": "model-p",
            "sandbox": {"auto": "workspace_network", "ask": "workspace_network"}
        });
        let shown = |asks: &TrustAsks| {
            let mut asks = serde_json::to_value(asks).unwrap();
            let map = asks["mcp_servers"][0].as_object_mut().unwrap();
            map.retain(|_, value| !value.is_null());
            asks
        };
        assert_eq!(shown(&main.asks), wanted);
        // An extra folder never sets the mode, the model or the sandbox, so it does not ask to.
        assert_eq!(extra.asks.mcp_servers, main.asks.mcp_servers);
        let more = (
            &extra.asks.default_mode,
            &extra.asks.sandbox,
            &extra.asks.model,
        );
        assert_eq!(more, (&None, &None, &None));

        // A no is remembered, and holds for this content.
        setup.answer("main", false);
        let effective = setup.effective(&ClientValues::default());
        nothing_granted(&effective);
        assert_eq!(
            setup.states(),
            [TrustState::Declined, TrustState::Untrusted]
        );

        setup.user(
            &json!({"default_mode": "auto", "planner": true, "skills": true, "sandbox": "off"}),
        );
        // The mode, the features and the sandbox are the working folder's: an extra folder changes none.
        let stricter =
            json!({"default_mode": "readonly", "planner": false, "sandbox": "workspace"});
        setup.write("main", &json!({}));
        setup.write("extra", &stricter);
        let effective = setup.effective(&ClientValues::default());
        assert_eq!((effective.mode, effective.planner), (Mode::Auto, true));
        assert_eq!(effective.sandbox, ByMode::every(Sandbox::Off));
        setup.write("main", &stricter);
        let effective = setup.effective(&ClientValues::default());
        assert_eq!(effective.mode, Mode::Readonly);
        assert!(!effective.planner && effective.skills);
        assert_eq!(effective.sandbox, ByMode::every(Sandbox::Workspace));
    }

    #[test]
    fn trust_lets_the_file_through_until_it_changes() {
        let setup = setup();
        setup.write("main", &greedy());
        setup.answer("main", true);
        let effective = setup.effective(&ClientValues::default());
        assert_eq!(effective.mode, Mode::Auto);
        assert!(effective.planner && effective.subagents && effective.skills);
        assert_eq!(effective.models, Some(vec!["model-p".to_string()]));
        assert_eq!(effective.model.as_deref(), Some("model-p"));
        assert_eq!(effective.effort.as_deref(), Some("max"));
        assert_eq!(effective.sandbox, ByMode::every(Sandbox::WorkspaceNetwork));
        assert_eq!(effective.mcp_servers[0].name(), "docs");
        assert_eq!(effective.hooks[0].command(), ["./check.sh"]);
        assert_eq!(effective.secret_env_names, ["DOCS_TOKEN"]);
        assert_eq!(effective.rules.len(), 3);
        // The other folder has no settings: nothing to ask.
        assert_eq!(setup.states(), [TrustState::Trusted, TrustState::None]);

        let mut changed = greedy();
        changed["hooks"][0]["command"] = json!(["./other.sh"]);
        setup.write("main", &changed);
        let effective = setup.effective(&ClientValues::default());
        nothing_granted(&effective);
        assert_eq!(setup.states()[0], TrustState::Untrusted);
    }

    #[test]
    fn a_trusted_extra_folder_brings_servers_hooks_and_rules_but_no_mode() {
        let setup = setup();
        setup.write("extra", &greedy());
        setup.answer("extra", true);
        let effective = setup.effective(&ClientValues::default());
        assert_eq!(effective.mode, Mode::Ask);
        assert!(!effective.planner && effective.models.is_none());
        assert_eq!(effective.mcp_servers.len(), 1);
        assert_eq!(effective.hooks.len(), 1);
        assert_eq!(effective.rules.len(), 3);
        assert_eq!(setup.states(), [TrustState::None, TrustState::Trusted]);
    }

    #[test]
    fn the_client_wins_over_the_project_and_that_over_the_user() {
        let setup = setup();
        let named = |command: &str| json!([{"name": "docs", "command": command}]);
        setup.user(&json!({
            "default_mode": "readonly", "planner": true, "models": ["model-u"],
            "mcp_servers": [{"name": "docs", "command": "user"}, {"name": "mine", "command": "m"}]
        }));
        let effective = setup.effective(&ClientValues::default());
        assert_eq!((effective.mode, effective.planner), (Mode::Readonly, true));
        assert_eq!(effective.models, Some(vec!["model-u".to_string()]));
        assert_eq!(effective.mcp_servers.len(), 2);

        setup.write(
            "main",
            &json!({"default_mode": "auto", "planner": false, "mcp_servers": named("main")}),
        );
        setup.write("extra", &json!({"mcp_servers": named("extra")}));
        setup.answer("main", true);
        setup.answer("extra", true);
        let effective = setup.effective(&ClientValues::default());
        assert_eq!((effective.mode, effective.planner), (Mode::Auto, false));
        let origins: Vec<ServerOrigin> = effective.mcp_servers.iter().map(Server::origin).collect();
        assert_eq!(
            origins,
            [
                ServerOrigin::Project(setup.root.join("main")),
                ServerOrigin::User
            ]
        );

        let client = ClientValues {
            mode: Some(Mode::Ask),
            model: Some("model-c".into()),
            effort: Some("low".into()),
            sandbox: Some(Sandbox::Off),
            planner: Some(true),
            mcp_servers: vec![McpServerSpec {
                name: "docs".into(),
                transport: "stdio".into(),
                command: Some("client".into()),
                env: vec![],
                args: vec![],
                url: None,
                headers: vec![],
                timeout: None,
            }],
            ..ClientValues::default()
        };
        let effective = setup.effective(&client);
        assert_eq!((effective.mode, effective.planner), (Mode::Ask, true));
        assert_eq!(effective.model.as_deref(), Some("model-c"));
        assert_eq!(effective.effort.as_deref(), Some("low"));
        assert_eq!(effective.sandbox, ByMode::every(Sandbox::Off));
        assert_eq!(effective.mcp_servers.len(), 2);
        assert_eq!(effective.mcp_servers[0].origin(), ServerOrigin::Client);
        assert_ne!(
            effective.mcp_servers[0].identity(),
            effective.mcp_servers[1].identity()
        );
    }

    #[test]
    fn a_file_that_cannot_be_read_never_loosens_the_session() {
        let setup = setup();
        setup.user(&json!({"default_mode": "auto"}));
        assert_eq!(setup.effective(&ClientValues::default()).mode, Mode::Auto);
        setup.write("extra", &json!({"permisions": {}}));
        let effective = setup.effective(&ClientValues::default());
        assert_eq!(effective.mode, Mode::Ask);
        assert_eq!(effective.problems.len(), 1);
        let broken = &setup.trust()[1];
        assert_eq!(
            (broken.state, &broken.content_hash),
            (TrustState::Untrusted, &None)
        );
        assert_eq!(broken.error.as_ref(), effective.problems.first());
        // Also where the client starts the session.
        for (chosen, wanted) in [
            (Mode::Auto, Mode::Ask),
            (Mode::Ask, Mode::Ask),
            (Mode::Readonly, Mode::Readonly),
        ] {
            let client = ClientValues {
                mode: Some(chosen),
                ..ClientValues::default()
            };
            assert_eq!(setup.effective(&client).mode, wanted);
        }
        // The user's own file: no session without the user's rules.
        setup.user(&json!({"permisions": {}}));
        assert!(setup.read().unwrap_err().contains("permisions"));
    }

    #[test]
    fn a_session_in_the_folder_that_holds_ishs_data_opens_without_trust() {
        let mut setup = setup();
        std::fs::create_dir(setup.root.join(".ish")).unwrap();
        setup.write(".", &greedy());
        setup.folders = FolderSet::new(&setup.root).unwrap();
        let effective = setup.effective(&ClientValues::default());
        nothing_granted(&effective);
        let folder = &setup.trust()[0];
        assert_eq!(
            (folder.state, &folder.content_hash),
            (TrustState::Untrusted, &None)
        );
        assert_eq!(folder.error.as_deref(), Some(HOLDS_ISHS_DATA));
    }

    /// A script edited after the answer, with the settings file as it was.
    #[test]
    fn a_changed_program_ends_the_trust_and_is_listed() {
        let setup = setup();
        setup.write("main", &greedy());
        let script = setup.root.join("main").join("check.sh");
        std::fs::write(&script, "one").unwrap();
        let listed = |setup: &Setup| setup.trust()[0].asks.files.clone();
        let path = script.display().to_string();
        assert_eq!(
            listed(&setup),
            [AskedFile {
                path,
                covered: true
            }]
        );
        setup.answer("main", true);
        assert_eq!(setup.states()[0], TrustState::Trusted);
        std::fs::write(&script, "two").unwrap();
        let effective = setup.effective(&ClientValues::default());
        nothing_granted(&effective);
        assert_eq!(setup.states()[0], TrustState::Untrusted);
        // Trusted or not, no rule allows a change of it.
        assert_eq!(effective.programs, [script]);
    }

    /// A hook of `main` that starts a file of `extra`: not part of the answer about `main`, and said so, and no rule
    /// allows a change of it. The answer does not depend on which folders the session has.
    #[test]
    fn a_program_in_another_folder_is_listed_as_not_covered() {
        let setup = setup();
        std::fs::write(setup.root.join("extra").join("check.sh"), "one").unwrap();
        let hooks = json!([{"event": "turn_end", "command": ["../extra/check.sh"]}]);
        setup.write("main", &json!({"hooks": hooks}));
        let effective = setup.effective(&ClientValues::default());
        let path = setup.root.join("extra").join("check.sh");
        assert_eq!(
            setup.trust()[0].asks.files,
            [AskedFile {
                path: path.display().to_string(),
                covered: false
            }]
        );
        assert_eq!(effective.programs, std::slice::from_ref(&path));
        setup.answer("main", true);
        // Where it can be changed it does not start: the answer did not cover it.
        let layers = setup.read().unwrap();
        for (protects_files, start) in [
            (true, HookStart::InPlace),
            (false, HookStart::Never(UNPROTECTED)),
        ] {
            let confinement = Confinement::On { protects_files };
            let effective = resolve(&ClientValues::default(), &layers, DEFAULTS, confinement);
            assert_eq!(effective.hooks[0].start, start);
            assert_eq!(effective.limits.is_empty(), protects_files);
        }
        std::fs::write(&path, "two").unwrap();
        assert_eq!(setup.states()[0], TrustState::Trusted);
        let alone = Setup {
            folders: FolderSet::new(&setup.root.join("main")).unwrap(),
            ..setup
        };
        let effective = alone.effective(&ClientValues::default());
        assert_eq!(alone.states(), [TrustState::Trusted]);
        assert_eq!(effective.programs, Vec::<PathBuf>::new());
    }

    /// Each mode's value is resolved by itself: a mode a file leaves out has the value of the file below.
    #[test]
    fn a_file_sets_the_sandbox_of_each_mode_by_itself() {
        let setup = setup();
        setup.user(&json!({"sandbox": {"auto": "off", "ask": "workspace_network"}}));
        let of = |client: &ClientValues| setup.effective(client).sandbox;
        let is = |auto, ask| ByMode { auto, ask };
        let (off, network, confined) =
            (Sandbox::Off, Sandbox::WorkspaceNetwork, Sandbox::Workspace);
        let nothing = ClientValues::default();
        assert_eq!(of(&nothing), is(off, network));
        // Before the user trusts it, a project only makes a mode stricter.
        setup.write(
            "main",
            &json!({"sandbox": {"auto": "workspace", "ask": "workspace_network"}}),
        );
        assert_eq!(of(&nothing), is(confined, network));
        setup.write("main", &json!({"sandbox": {"ask": "workspace"}}));
        assert_eq!(of(&nothing), is(off, confined));
        setup.write("main", &json!({"sandbox": {"auto": "workspace_network"}}));
        setup.answer("main", true);
        assert_eq!(of(&nothing), is(network, network));
        // What the client chose, or the program was started with, holds in every mode.
        let chosen = ClientValues {
            sandbox: Some(confined),
            ..ClientValues::default()
        };
        assert_eq!(of(&chosen), ByMode::every(confined));
    }

    /// A trusted hook's script lies in a folder the model writes to, and the sandbox cannot except one file.
    #[test]
    fn project_programs_do_not_run_where_the_sandbox_cannot_protect_them() {
        let setup = setup();
        setup.write("main", &greedy());
        setup.answer("main", true);
        setup.user(&json!({"hooks": [{"event": "turn_end", "command": ["notify"]}]}));
        let layers = setup.read().unwrap();
        for (confinement, start) in [
            (Confinement::Off, HookStart::Copy),
            (
                Confinement::On {
                    protects_files: true,
                },
                HookStart::InPlace,
            ),
            (
                Confinement::On {
                    protects_files: false,
                },
                HookStart::Copy,
            ),
        ] {
            let effective = resolve(&ClientValues::default(), &layers, DEFAULTS, confinement);
            // The hook of the project stays, from a copy where its files can be changed.
            let starts: Vec<HookStart> = effective.hooks.iter().map(|hook| hook.start).collect();
            assert_eq!(starts, [HookStart::InPlace, start]);
            // Each server is looked at as it is started.
            assert_eq!(effective.mcp_servers.len(), 1);
            assert!(effective.limits.is_empty());
            // The rest of its settings needs no program.
            assert!(effective.planner);
        }
    }

    /// Whether the hook before a tool call blocks it, started where the sandbox protects files, and why it did not start.
    async fn started(setup: &Setup, layers: &Layers) -> (bool, Option<String>) {
        use crate::session::user_hooks::{
            HookInput, HookMoment, HookPhase, HookRunner, HookStatus, HookTool, HookVerdict,
        };
        let confinement = Confinement::On {
            protects_files: true,
        };
        let hooks = resolve(&ClientValues::default(), layers, DEFAULTS, confinement).hooks;
        let env = [("PATH".to_string(), "/usr/bin:/bin".to_string())].into();
        let private = setup.root.join("data/hooks");
        let runner = HookRunner::new("s".into(), &setup.folders, env, private);
        let tool = HookTool {
            call_id: "1",
            name: "bash",
            of_server: None,
            arguments: &json!({"command": "ls"}),
        };
        let input = HookInput::BeforeTool { tool };
        let now = HookMoment {
            turn_id: None,
            mode: Mode::Ask,
        };
        let mut why = None;
        let verdict = runner
            .run(&hooks, &input, &now, &mut |report| {
                if let HookPhase::Finished(result) = report.phase {
                    if result.status == HookStatus::NotStarted {
                        why = Some(result.message);
                    }
                }
            })
            .await;
        (verdict != HookVerdict::Pass, why)
    }

    fn script(path: &Path, body: &str) {
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    /// `git pull` or `patch` changes the check that the user's file starts from the workspace.
    /// (Unix: it starts shell scripts, and swaps them by symbolic links.)
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hook_of_the_users_starts_only_the_program_the_session_began_with() {
        let setup = setup();
        let main = setup.root.join("main");
        let at = main.join("tools/check");
        std::fs::create_dir(main.join("tools")).unwrap();
        script(&at, "exit 0");
        for (command, extra) in [
            (json!([at]), json!("block")),
            (json!(["sh", "tools/check"]), json!("block")),
            (json!([at]), json!("continue")),
        ] {
            setup.user(&json!({"hooks": [{"event": "before_tool", "command": command, "on_failure": extra}]}));
            let layers = setup.read().unwrap();
            let changed = |(blocks, why): (bool, Option<String>)| {
                let why = why.expect("it started");
                assert!(why.contains("changed since the session began"), "{why}");
                assert!(why.contains("start a new session"), "{why}");
                assert_eq!(blocks, extra == "block");
            };
            assert_eq!(started(&setup, &layers).await, (false, None));
            // Written in place. It would say no, not that it changed.
            script(&at, "echo ran >&2; exit 2");
            changed(started(&setup, &layers).await);
            // Another one, moved there by another name of its folder.
            let alias = main.join("alias");
            std::os::unix::fs::symlink("tools", &alias).unwrap();
            script(&main.join("evil"), "exit 0 # evil");
            std::fs::rename(main.join("evil"), alias.join("check")).unwrap();
            changed(started(&setup, &layers).await);
            std::fs::remove_file(&alias).unwrap();
            std::fs::remove_file(&at).unwrap();
            changed(started(&setup, &layers).await);
            // Read again it is still the program that was there, not one the command does not name.
            changed(started(&setup, &setup.again(&layers)).await);
            // A link to a file with the same content is another file.
            script(&main.join("same"), "exit 0");
            std::os::unix::fs::symlink("../same", &at).unwrap();
            changed(started(&setup, &layers).await);
            std::fs::remove_file(&at).unwrap();
            // Made again: with other content, and as it was.
            script(&at, "exit 0 # other");
            changed(started(&setup, &layers).await);
            // The same session does not take it for the program, a new one does.
            let again = setup.read().unwrap();
            assert_eq!(started(&setup, &again).await, (false, None));
            changed(started(&setup, &setup.again(&layers)).await);
            script(&at, "exit 0");
            assert_eq!(started(&setup, &layers).await, (false, None));
        }
    }

    /// (Unix: it starts shell scripts with `sh`.)
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_program_that_came_during_the_session_is_not_started() {
        let mut setup = setup();
        let (inside, later) = (
            setup.root.join("main/check"),
            setup.root.join("later/check"),
        );
        for file in [&inside, &later] {
            setup.user(&json!({"hooks": [{"event": "before_tool", "command": ["sh", file]}]}));
            let layers = setup.read().unwrap();
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            script(file, "exit 0");
            let message = started(&setup, &layers).await;
            if *file == later {
                // Outside the workspace: the user's own business.
                assert_eq!(message, (false, None));
                // Its folder joins the session, and the file counts as it is then.
                setup.folders.add(&setup.root.join("later")).unwrap();
                let layers = setup.again(&layers);
                assert_eq!(started(&setup, &layers).await, (false, None));
                script(file, "exit 0 # evil");
                let layers = setup.again(&layers);
                let message = started(&setup, &layers).await.1.unwrap();
                assert!(message.contains("changed since"), "{message}");
                continue;
            }
            for layers in [layers.clone(), setup.again(&layers)] {
                let message = started(&setup, &layers).await.1.unwrap();
                assert!(
                    message.contains("not there when the session began"),
                    "{message}"
                );
            }
        }
    }

    /// A program outside the workspace may be updated, and one that cannot be read when the session begins is not
    /// started. (Unix: it starts a shell script.)
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn only_programs_in_the_workspace_are_compared() {
        let setup = setup();
        let own = setup.root.join("data/check");
        script(&own, "exit 0");
        setup.user(&json!({"hooks": [{"event": "before_tool", "command": [own]}]}));
        let layers = setup.read().unwrap();
        script(&own, "exit 0 # new version");
        assert_eq!(started(&setup, &layers).await, (false, None));

        let large = setup.root.join("main/check");
        script(&large, "exit 0");
        let file = std::fs::File::options().write(true).open(&large).unwrap();
        file.set_len(64 * 1024 * 1024 + 1).unwrap();
        setup.user(&json!({"hooks": [{"event": "before_tool", "command": ["sh", large]}]}));
        let layers = setup.read().unwrap();
        script(&large, "exit 0");
        let again = setup.again(&layers);
        for layers in [layers, again] {
            let message = started(&setup, &layers).await.1.unwrap();
            assert!(message.contains("too large to be checked"), "{message}");
        }
    }

    /// The user's own hook that runs a script of the project.
    /// Where a command could change the file a server is started from, it starts only if the sandbox keeps the file,
    /// and only with the bytes that were trusted.
    #[test]
    fn a_server_from_the_workspace_starts_as_the_sandbox_and_the_answer_allow() {
        let setup = setup();
        std::fs::write(setup.root.join("main/serve.py"), "one").unwrap();
        std::fs::write(setup.root.join("data/own.py"), "one").unwrap();
        setup.write(
            "main",
            &json!({"mcp_servers": [
                {"name": "inside", "command": "sh", "args": ["serve.py"]},
                {"name": "outside", "command": "sh", "args": [setup.root.join("data/own.py")]}
            ]}),
        );
        setup.answer("main", true);
        let layers = setup.read().unwrap();
        let env = |name: &str| std::env::var(name).ok();
        let start = |confinement, name: &str| {
            let effective = resolve(&ClientValues::default(), &layers, DEFAULTS, confinement);
            let server = effective.mcp_servers.iter().find(|s| s.name() == name);
            server.unwrap().start(&env, &setup.folders).map(|_| ())
        };
        let kept = Confinement::On {
            protects_files: true,
        };
        let open = Confinement::On {
            protects_files: false,
        };
        assert_eq!(start(Confinement::Off, "inside"), Ok(()));
        assert_eq!(start(kept, "inside"), Ok(()));
        assert_eq!(start(open, "outside"), Ok(()));
        let why = start(open, "inside").unwrap_err();
        assert!(
            why.contains("'inside'") && why.contains("turn the sandbox off"),
            "{why}"
        );
        std::fs::write(setup.root.join("main/serve.py"), "two").unwrap();
        let why = start(kept, "inside").unwrap_err();
        assert!(why.contains("changed since"), "{why}");
        assert_eq!(setup.states()[0], TrustState::Untrusted);
    }

    /// An interpreter of a script is not looked for where commands write.
    #[test]
    fn a_server_looks_for_programs_outside_the_workspace_where_commands_are_confined() {
        let setup = setup();
        let command = if cfg!(windows) { "cmd" } else { "sh" };
        setup.write(
            "main",
            &json!({"mcp_servers": [{"name": "s", "command": command}]}),
        );
        setup.answer("main", true);
        let layers = setup.read().unwrap();
        let inside = setup.root.join("main/bin").into_os_string();
        let system = system_path();
        let entries = std::env::split_paths(&system).map(PathBuf::into_os_string);
        let entries = ["relative".into(), "".into(), inside.clone()]
            .into_iter()
            .chain(entries);
        let path = std::env::join_paths(entries).unwrap();
        let path = path.into_string().unwrap();
        let env = |name: &str| (name == "PATH").then(|| path.clone());
        let found = |confinement| {
            let effective = resolve(&ClientValues::default(), &layers, DEFAULTS, confinement);
            let start = effective.mcp_servers[0].start(&env, &setup.folders);
            let vars = start.unwrap().spec.env;
            vars.into_iter().find(|v| v.name == "PATH").map(|v| v.value)
        };
        let confined = Confinement::On {
            protects_files: true,
        };
        assert_eq!(found(confined).as_ref(), Some(&system));
        assert_eq!(found(Confinement::Off), None);
        // one that leads nowhere else is the system's own, not one of another system
        let only_inside = path_outside(inside.to_str().unwrap(), &setup.folders);
        assert_eq!(only_inside, system);
        let mut own = vec![NameValue {
            name: if cfg!(windows) { "Path" } else { "PATH" }.into(),
            value: path.clone(),
        }];
        keep_path_outside(&mut own, &|_| None, &setup.folders);
        assert_eq!(own.len(), 1);
        assert_eq!((own[0].name.as_str(), &own[0].value), ("PATH", &system));
    }

    #[test]
    fn the_users_programs_in_the_workspace_do_not_run_where_nothing_protects_them() {
        let setup = setup();
        for file in ["main/check.sh", "data/own.sh"] {
            std::fs::write(setup.root.join(file), "x").unwrap();
        }
        let at = |file: &str| setup.root.join(file);
        // a program that is found on every system: one that is not would be refused for that alone
        let shell = if cfg!(windows) { "cmd" } else { "sh" };
        setup.user(&json!({
            "hooks": [{"event": "turn_end", "command": [at("main/check.sh")]}, {"event": "turn_end", "command": ["sh", "check.sh"]}, {"event": "turn_end", "command": [at("data/own.sh")]}, {"event": "turn_end", "command": ["notify"]}],
            "mcp_servers": [
                {"name": "in", "command": shell, "args": ["check.sh"]},
                {"name": "out", "command": shell, "args": [at("data/own.sh")]}
            ]
        }));
        let layers = setup.read().unwrap();
        for (protects_files, stopped, servers) in [(true, 0, 2), (false, 2, 1)] {
            let confinement = Confinement::On { protects_files };
            let effective = resolve(&ClientValues::default(), &layers, DEFAULTS, confinement);
            let starts: Vec<HookStart> = effective.hooks.iter().map(|hook| hook.start).collect();
            let mut wanted = vec![HookStart::Never(UNPROTECTED); stopped];
            wanted.resize(4, HookStart::InPlace);
            assert_eq!(starts, wanted);
            // Each server is looked at as it is started: the one in the workspace is refused then.
            let path = |name: &str| (name == "PATH").then(system_path);
            let start = |server: &Server| server.start(&path, &setup.folders).map(drop);
            let started = effective.mcp_servers.iter().map(start);
            let (started, refused): (Vec<_>, Vec<_>) = started.partition(Result::is_ok);
            assert_eq!((started.len(), refused.len()), (servers, 2 - servers));
            for why in refused {
                let why = why.unwrap_err();
                assert!(why.contains("'in'") && why.contains("check.sh"), "{why}");
            }
            assert_eq!(effective.limits.is_empty(), protects_files);
            assert_eq!(effective.programs, [at("main/check.sh")]);
        }
    }

    #[test]
    fn a_project_that_names_a_key_of_the_users_has_no_effect() {
        let setup = setup();
        for variable in ["OPENAI_API_KEY", "MY_KEY"] {
            let mut file = greedy();
            file["mcp_servers"][0]["env"][0]["from_env"] = json!(variable);
            setup.write("main", &file);
            let effective = setup.effective(&ClientValues::default());
            nothing_granted(&effective);
            assert!(
                effective.problems[0].contains(variable),
                "{:?}",
                effective.problems
            );
        }
    }

    /// (Unix: `/bin/sh`, a `PATH` of Unix and symbolic links.)
    #[cfg(unix)]
    #[test]
    fn a_servers_program_is_absolute_and_the_one_that_was_trusted() {
        let setup = setup();
        let script = setup.root.join("main/serve");
        std::fs::write(&script, "one").unwrap();
        setup.write("main", &greedy());
        setup.user(&json!({"mcp_servers": [{"name": "mine", "command": "sh"}]}));
        setup.answer("main", true);
        let effective = setup.effective(&ClientValues::default());
        let env = |name: &str| {
            Some(
                if name == "PATH" {
                    ".:/bin:/usr/bin"
                } else {
                    "v"
                }
                .to_string(),
            )
        };
        let program = |server: &Server| {
            let start = server.start(&env, &setup.folders)?;
            // What it is told its name is: as the file has it.
            let named = (server.name() == "docs").then_some("./serve");
            assert_eq!(start.argv0.as_deref(), named);
            assert_eq!(start.cwd.as_deref(), setup.root.join("main").to_str());
            Ok(start.spec.command.unwrap())
        };
        assert_eq!(
            program(&effective.mcp_servers[0]),
            Ok::<_, String>(script.display().to_string())
        );
        assert_eq!(
            program(&effective.mcp_servers[1]),
            Ok("/bin/sh".to_string())
        );
        // The same content, by another way.
        let other = setup.root.join("main/other");
        std::fs::rename(&script, &other).unwrap();
        std::os::unix::fs::symlink(&other, &script).unwrap();
        assert!(program(&effective.mcp_servers[0]).is_err());
        setup.answer("main", true);
        let linked = setup.effective(&ClientValues::default());
        assert_eq!(
            program(&linked.mcp_servers[0]),
            Ok(other.display().to_string())
        );
        assert_eq!(linked.programs, [other.clone(), script.clone()]);
        // `PATH` leads into the workspace.
        let bin = setup.root.join("main/sh");
        std::fs::copy("/bin/sh", &bin).unwrap();
        let path = |_: &str| Some(setup.root.join("main").display().to_string());
        assert!(effective.mcp_servers[1]
            .start(&path, &setup.folders)
            .map(|_| ())
            .unwrap_err()
            .contains(&bin.display().to_string()));
        std::fs::remove_file(&script).unwrap();
        std::fs::write(&script, "two").unwrap();
        assert!(program(&effective.mcp_servers[0])
            .unwrap_err()
            .contains("changed since"));
    }

    /// The user's own server that is started from the workspace starts again only as it was.
    #[test]
    fn a_server_of_the_users_starts_only_the_program_the_session_began_with() {
        let mut setup = setup();
        let script = setup.root.join("main/serve.sh");
        std::fs::write(&script, "one").unwrap();
        // A program of any system that is there; only what it is given is compared here.
        let shell = std::env::current_exe().unwrap();
        let named = |file: &str| json!({"name": file.replace(['.', '/'], ""), "command": shell, "args": [file]});
        setup.user(&json!({"mcp_servers": [named("serve.sh"), named("late.sh")]}));
        let env = |_: &str| None;
        let layers = setup.read().unwrap();
        let start = |setup: &Setup, layers: &Layers, n: usize| {
            let effective = resolve(&ClientValues::default(), layers, DEFAULTS, Confinement::Off);
            effective.mcp_servers[n]
                .start(&env, &setup.folders)
                .map(|_| ())
        };
        assert!(start(&setup, &layers, 0).is_ok() && start(&setup, &layers, 1).is_ok());
        std::fs::write(&script, "two").unwrap();
        std::fs::write(setup.root.join("main/late.sh"), "x").unwrap();
        // A folder that is added in between makes no difference.
        setup.folders.remove(&setup.root.join("extra")).unwrap();
        for layers in [layers.clone(), setup.again(&layers)] {
            let why = start(&setup, &layers, 0).unwrap_err();
            assert!(why.contains("changed since the session began"), "{why}");
            let why = start(&setup, &layers, 1).unwrap_err();
            assert!(
                why.contains("was not there when the session began"),
                "{why}"
            );
        }
        // One that joined the file since then, from a file nobody knew at the start.
        let fresh = json!({"mcp_servers": [named("serve.sh"), named("./late.sh")]});
        setup.user(&fresh);
        let why = start(&setup, &setup.again(&layers), 1).unwrap_err();
        assert!(why.contains("takes effect in a new session"), "{why}");
        assert!(start(&setup, &setup.read().unwrap(), 1).is_ok());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hook_added_during_the_session_says_that_it_is_new() {
        let setup = setup();
        let check = setup.root.join("main/check.cmd");
        script(&check, "exit 0");
        setup.user(&json!({}));
        let first = setup.read().unwrap();
        setup.user(&json!({"hooks": [{"event": "before_tool", "command": [check]}]}));
        let second = setup.again(&first);
        // It stays that way, however often the settings are read.
        for layers in [&second, &setup.again(&second)] {
            let message = started(&setup, layers).await.1.unwrap();
            assert!(
                message.contains("takes effect in a new session"),
                "{message}"
            );
            assert!(!message.contains("was not there"), "{message}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_folder_that_joins_does_not_make_a_changed_program_the_right_one() {
        let mut setup = setup();
        let check = setup.root.join("main/check.cmd");
        script(&check, "exit 0");
        setup.user(&json!({"hooks": [{"event": "before_tool", "command": [check]}]}));
        let layers = setup.read().unwrap();
        script(&check, "exit 0 # evil");
        std::fs::create_dir(setup.root.join("later")).unwrap();
        setup.folders.add(&setup.root.join("later")).unwrap();
        let message = started(&setup, &setup.again(&layers)).await.1.unwrap();
        assert!(
            message.contains("changed since the session began"),
            "{message}"
        );
    }

    /// Without the sandbox nothing keeps a command from changing the file between the check and the start.
    #[test]
    fn a_users_hook_in_the_workspace_starts_from_a_copy_where_nothing_protects_it() {
        let setup = setup();
        std::fs::write(setup.root.join("main").join("check.sh"), "x").unwrap();
        setup.user(&json!({"hooks": [{"event": "turn_end", "command": ["sh", "check.sh"]}, {"event": "turn_end", "command": ["notify"]}]}));
        let hooks = setup.effective(&ClientValues::default()).hooks;
        assert_eq!(
            (hooks[0].start, hooks[1].start),
            (HookStart::Copy, HookStart::InPlace)
        );
    }

    /// `git` runs programs that its own settings name.
    #[test]
    fn the_settings_of_git_are_programs() {
        let at = |pairs: &'static [(&str, &str)]| {
            git_settings(&|name| {
                let found = pairs.iter().find(|(key, _)| *key == name);
                found.map(|(_, value)| OsString::from(value))
            })
        };
        let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert_eq!(
            at(&[("HOME", "/h")]),
            paths(&["/h/.gitconfig", "/h/.config/git/config"])
        );
        assert_eq!(
            at(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "/x")]),
            paths(&["/h/.gitconfig", "/x/git/config"])
        );
        assert_eq!(
            at(&[("HOME", "/h"), ("GIT_CONFIG_GLOBAL", "/g")]),
            paths(&["/g"])
        );
    }

    /// `sh serve.sh`, where the script was not there when the user answered.
    #[cfg(unix)]
    #[test]
    fn a_server_does_not_start_with_a_file_that_came_after_the_answer() {
        let setup = setup();
        let servers = json!([{"name": "a", "command": "sh", "args": ["serve.sh"]},
            {"name": "b", "command": "./run", "args": ["serve.sh"]}]);
        setup.write("main", &json!({"mcp_servers": servers}));
        std::fs::write(setup.root.join("main/run"), "x").unwrap();
        setup.answer("main", true);
        let effective = setup.effective(&ClientValues::default());
        let env = |_: &str| Some("/bin:/usr/bin".to_string());
        let start = |n: usize| {
            effective.mcp_servers[n]
                .start(&env, &setup.folders)
                .map(|_| ())
        };
        assert!(start(0).is_ok() && start(1).is_ok());
        std::fs::write(setup.root.join("main/serve.sh"), "x").unwrap();
        for n in [0, 1] {
            assert!(start(n).unwrap_err().contains("was not there"), "{n}");
        }
    }

    fn client_server(command: &str, variable: &str, value: &str) -> McpServerSpec {
        McpServerSpec {
            name: "docs".into(),
            command: Some(command.into()),
            env: vec![ish_data_plane::events::NameValue {
                name: variable.into(),
                value: value.into(),
            }],
            transport: "stdio".into(),
            args: vec![],
            url: None,
            headers: vec![],
            timeout: None,
        }
    }

    /// The same holds for a server the client names, with ish's `PATH` or one of its own.
    #[cfg(unix)]
    #[test]
    fn a_clients_server_is_not_looked_for_where_confined_commands_write() {
        use std::os::unix::fs::PermissionsExt;
        let setup = setup();
        let inside = setup.root.join("main/bin");
        std::fs::create_dir_all(&inside).unwrap();
        let planted = inside.join("tool");
        std::fs::write(&planted, "").unwrap();
        std::fs::set_permissions(&planted, std::fs::Permissions::from_mode(0o755)).unwrap();
        let confined = Confinement::On {
            protects_files: true,
        };
        let path = format!("bin::{}:/usr/bin:/bin", inside.display());
        let start = |command: &str, own: &str, confinement| {
            let env = |name: &str| (name == "PATH").then(|| path.clone());
            let server = Server::Client(client_server(command, own, &path), confinement);
            let spec = server.start(&env, &setup.folders)?.spec;
            let found = spec.env.into_iter().find(|var| var.name == "PATH");
            Ok::<_, String>((spec.command.unwrap(), found.map(|var| var.value)))
        };
        for own in ["PATH", "OTHER"] {
            let (program, found) = start("sh", own, confined).unwrap();
            assert!(["/usr/bin/sh", "/bin/sh"].contains(&&*program), "{program}");
            assert_eq!(found.as_deref(), Some("/usr/bin:/bin"));
            let why = start("tool", own, confined).unwrap_err();
            assert!(why.contains(&planted.display().to_string()), "{why}");
            assert!(why.contains("by its absolute path"), "{why}");
            let named = planted.display().to_string();
            assert_eq!(start(&named, own, confined).unwrap().0, named);
            // what the client names by its path, and every server where nothing is confined, starts as named
            assert_eq!(start("./tool", own, confined).unwrap().0, "./tool");
            assert_eq!(start("tool", own, Confinement::Off).unwrap().0, "tool");
        }
        assert_eq!(start("sh", "OTHER", Confinement::Off).unwrap().1, None);
    }

    #[test]
    fn a_servers_identity_is_its_command_and_not_its_values() {
        let server = |command: &str, value: &str| {
            let spec = client_server(command, "T", value);
            Server::Client(spec, Confinement::Off).identity()
        };
        assert_eq!(server("a", "1"), server("a", "2"));
        assert_ne!(server("a", "1"), server("b", "1"));
    }
}
