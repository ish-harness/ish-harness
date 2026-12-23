//! One set of values from the client, the project files, the user's file and the defaults, in that order.
//!
//! A project file comes with the repository. Until the user trusts its folder with exactly its content, it can only
//! make the session stricter: its asking and denying rules hold, a stricter mode holds, and it can switch planner,
//! subagents and skills off. Everything else is withheld and listed in a [`TrustRequest`]. The files of the extra
//! folders bring rules, hooks and servers only: the model, the effort, the mode, the features and the sandbox are the
//! working folder's.
//!
//! What the user wrote or answered and what cannot be read (the user's file, the folder store) ends in an error, not
//! in a session without the user's rules. A project file that cannot be read has no effect, and since it may have held
//! rules the session starts asking (or read-only), also when the client starts it in `auto`. A mode the user sets
//! later is their answer to that.
//!
//! The instructions and skills of a folder that is not trusted are left out of the prompt and the commands.

use crate::session::rules::{Effect, Rule, ServerOrigin};
use crate::session::trust::project::{
    commands, lies_in_one, named_files, read, takes_a_credential, NamedFile, ProgramFile,
    ProjectState,
};
use crate::session::trust::{FolderStore, TrustStatus};
use crate::session::user_hooks::{in_no_folder, Hook, HookStart, UNPROTECTED, UNREADABLE};
use crate::settings::file::{load_user, Loaded, Origin, Sandbox, ServerEntry, SettingsFile};
use crate::settings::ContentHash;
use ish_caps::command_rule::{quote, shown};
use ish_caps::hook_command::{is_plain_name, resolve_program};
use ish_caps::workspace::{Folder, FolderSet};
use ish_data_plane::events::{McpServerSpec, Mode};
use ish_data_plane::paths::{canonicalize, strip_canonical_prefix};
use serde_json::json;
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

/// One folder of the session: what it brings, the user's answer about it and the rules the user keeps for it.
#[derive(Clone, Debug)]
pub struct ProjectLayer {
    folder: PathBuf,
    /// `Err`: why its settings have no effect.
    state: Result<ProjectState, String>,
    trust: TrustStatus,
    kept: Vec<Rule>,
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
        let (trust, kept) = if store.lies_in(folder)? {
            // Nothing was kept for it, so nothing of the user's is lost.
            (TrustStatus::Impossible, Vec::new())
        } else {
            let trust = match &state {
                Ok(state) => store.status(folder, &state.content)?,
                Err(_) => TrustStatus::New,
            };
            (trust, store.rules(folder)?)
        };
        Ok(Self {
            folder: folder.path().to_path_buf(),
            state,
            trust,
            kept,
        })
    }
}

/// Everything read from the disk for a session.
#[derive(Clone, Debug)]
pub struct Layers {
    user: Option<Loaded>,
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
    /// The files, as they were when the session began; `None`: one could not be read.
    files: Option<Vec<ProgramFile>>,
}

impl OwnCommand {
    fn read(words: Vec<String>, named: Vec<NamedFile>) -> Self {
        let files = named.into_iter().map(|NamedFile { name, path, .. }| {
            let content = Some(ContentHash::of(&read(&path).ok()?));
            Some(ProgramFile {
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
}

impl Layers {
    /// For layers that are read again in a session, such as for a folder that is added: the programs of the user's
    /// hooks count as they were when the session began. `earlier`: the layers in use until now.
    pub fn in_the_session_of(mut self, earlier: &Layers) -> Self {
        let folders: Vec<PathBuf> = earlier.projects.iter().map(|p| p.folder.clone()).collect();
        for own in &mut self.in_workspace {
            let before = earlier.in_workspace.iter().find(|e| e.words == own.words);
            let known = before.map_or(Some(&[][..]), |before| before.files.as_deref());
            own.files = known.zip(own.files.take()).map(|(known, now)| {
                // What was not there is left out, and the hook does not start: only a new folder brings files.
                let new = now.into_iter().filter(|file| {
                    !lies_in_one(&file.name, &folders) && !lies_in_one(&file.path, &folders)
                });
                known.iter().cloned().chain(new).collect()
            });
        }
        self
    }

    /// Reads the user's file, and for each folder what it brings and the user's answers about it. `secrets`: the names
    /// of the provider key variables and the declared secrets.
    pub fn read(
        user: &Path,
        folders: &FolderSet,
        store: &FolderStore,
        secrets: &[String],
    ) -> Result<Self, String> {
        let user = load_user(user).map_err(|error| error.to_string())?;
        let projects: Vec<ProjectLayer> = folders
            .iter()
            .map(|folder| ProjectLayer::read(folder, store, secrets))
            .collect::<Result<_, _>>()?;
        let own = user.iter().flat_map(|loaded| commands(&loaded.settings));
        let (mut programs, mut in_workspace) = (Vec::new(), Vec::new());
        for words in own {
            let mut named = named_files(&words, folders.cwd().path());
            named.retain(|file| file.decided_by().iter().any(|path| folders.holds(path)));
            if !named.is_empty() {
                let files = named.iter().flat_map(NamedFile::decided_by);
                programs.extend(files.filter(|path| folders.holds(path)));
                in_workspace.push(OwnCommand::read(words, named));
            }
        }
        for state in projects.iter().filter_map(|p| p.state.as_ref().ok()) {
            let files = state.protected.iter();
            programs.extend(files.filter(|path| folders.holds(path)).cloned());
        }
        programs.sort();
        programs.dedup();
        Ok(Self {
            user,
            projects,
            programs,
            in_workspace,
        })
    }
}

/// An MCP server of the session.
#[derive(Clone, Debug, PartialEq)]
pub enum Server {
    Client(McpServerSpec),
    File {
        entry: ServerEntry,
        origin: Origin,
        /// The files of the project it is started from, as they were when the user trusted them.
        files: Vec<ProgramFile>,
    },
}

impl Server {
    pub fn name(&self) -> &str {
        match self {
            Server::Client(spec) => &spec.name,
            Server::File { entry, .. } => &entry.name,
        }
    }

    pub fn origin(&self) -> ServerOrigin {
        match self {
            Server::Client(_) => ServerOrigin::Client,
            Server::File { origin, .. } => match origin {
                Origin::User => ServerOrigin::User,
                Origin::Project(folder) => ServerOrigin::Project(folder.clone()),
            },
        }
    }

    /// The server as it is started; `env` reads one variable of ish's environment. Its program is an absolute path then,
    /// and still the one the user trusted, by the path its links lead to. `folders`: the session's; no program is taken
    /// from one because `PATH` leads there.
    pub fn to_spec(
        &self,
        env: &dyn Fn(&str) -> Option<String>,
        folders: &FolderSet,
    ) -> Result<McpServerSpec, String> {
        let Server::File {
            entry,
            origin,
            files,
        } = self
        else {
            let Server::Client(spec) = self else {
                unreachable!("a server is the client's or a file's");
            };
            return Ok(spec.clone());
        };
        let failed = |why: String| format!("MCP server '{}': {why}", entry.name);
        for file in files {
            file.check("the folder was trusted").map_err(failed)?;
        }
        let mut spec = entry.to_spec(env)?;
        if let Some(command) = &mut spec.command {
            let folders: Vec<PathBuf> = folders.iter().map(|f| f.path().to_path_buf()).collect();
            if let Origin::Project(folder) = origin {
                let words = [vec![command.clone()], spec.args.clone()].concat();
                let known = |named: &NamedFile| files.iter().any(|file| file.name == named.name);
                if let Some(new) = named_files(&words, folder)
                    .iter()
                    .find(|named| !known(named))
                {
                    return Err(failed(format!(
                        "'{}' was not there when the folder was trusted",
                        new.name.display()
                    )));
                }
            }
            let program = if is_plain_name(command) {
                resolve_program(command, &env("PATH").unwrap_or_default())
                    .and_then(|program| in_no_folder(&program, &folders).map(|()| program))
            } else if let Origin::Project(folder) = origin {
                canonicalize(folder.join(&*command))
                    .map_err(|error| format!("'{command}': {error}"))
            } else {
                Ok(PathBuf::from(&*command))
            };
            *command = program
                .map_err(failed)?
                .into_os_string()
                .into_string()
                .map_err(|_| failed("its path is not Unicode".into()))?;
        }
        Ok(spec)
    }

    /// A hash of what the server is: how it is started or reached, and the names (never the values) of its variables
    /// and headers.
    pub fn identity(&self) -> String {
        let (transport, command, args, url, env, headers) = match self {
            Server::Client(s) => (
                &s.transport,
                &s.command,
                &s.args,
                &s.url,
                s.env.iter().map(|e| &e.name).collect::<Vec<_>>(),
                s.headers.iter().map(|h| &h.name).collect::<Vec<_>>(),
            ),
            Server::File { entry: s, .. } => (
                &s.transport,
                &s.command,
                &s.args,
                &s.url,
                s.env.iter().map(|e| &e.name).collect(),
                s.headers.iter().map(|h| &h.name).collect(),
            ),
        };
        let what = json!([self.name(), transport, command, args, url, env, headers]);
        crate::crypto::hash_sha256(what.to_string().as_bytes())
    }
}

/// What an untrusted project file asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustItemKind {
    McpServer,
    Hook,
    AllowRule,
    /// Instruction files and skills.
    Instructions,
    Mode,
    Feature,
    Models,
    Effort,
    Sandbox,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct TrustItem {
    pub kind: TrustItemKind,
    /// For a person; it holds no hidden character.
    pub text: String,
}

/// A file that a project's hook or server starts.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct TrustFile {
    pub path: PathBuf,
    /// The answer is about its bytes: a change asks again. `false`: the file lies outside the project's folder.
    pub covered: bool,
}

/// What is withheld from an untrusted project file. The answer goes to [`FolderStore::answer`] with `content`, so that
/// it is about what was shown.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct TrustRequest {
    pub folder: PathBuf,
    pub content: ContentHash,
    /// `Declined`: the user said no to this very file; it is shown, not asked again. `Impossible`: not asked either.
    pub status: TrustStatus,
    pub items: Vec<TrustItem>,
    /// The files its hooks and servers name. What these load themselves, and what is in a folder that is named, is not
    /// covered and not listed.
    pub files: Vec<TrustFile>,
}

/// The values a session runs with.
#[derive(Clone, Debug, PartialEq)]
pub struct Effective {
    /// `None`: nobody names one.
    pub model: Option<String>,
    pub effort: Option<String>,
    pub mode: Mode,
    pub sandbox: Sandbox,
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
    pub trust: Vec<TrustRequest>,
    /// The folders whose instructions, skills and commands may be used.
    pub trusted_folders: Vec<PathBuf>,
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

fn server_text(server: &ServerEntry) -> String {
    let mut text = format!("MCP server `{}` ({}): ", server.name, server.transport);
    match (&server.command, &server.url) {
        (Some(command), _) => {
            let words = [vec![command.clone()], server.args.clone()].concat();
            text.push_str(&format!("runs {}", quote(&words)));
        }
        (None, url) => {
            text.push_str(&format!(
                "connects to {}",
                url.as_deref().unwrap_or("nothing")
            ));
        }
    }
    for (what, taken) in [
        (
            "its environment",
            server
                .env
                .iter()
                .map(|e| (&e.name, &e.from_env))
                .collect::<Vec<_>>(),
        ),
        (
            "its headers",
            server
                .headers
                .iter()
                .map(|h| (&h.name, &h.from_env))
                .collect(),
        ),
    ] {
        if !taken.is_empty() {
            let taken: Vec<String> = taken
                .iter()
                .map(|(name, variable)| format!("{name} from {variable}"))
                .collect();
            text.push_str(&format!("; {what} has {}", taken.join(", ")));
        }
    }
    text
}

/// What the folder would bring if it were trusted.
fn withheld(
    file: &SettingsFile,
    instructions: &[String],
    first: bool,
    mode: Mode,
    features: [bool; 3],
    sandbox: Sandbox,
) -> Vec<TrustItem> {
    let mut items = Vec::new();
    let mut add = |kind, text: String| {
        items.push(TrustItem {
            kind,
            text: shown(&text),
        })
    };
    if !instructions.is_empty() {
        add(TrustItemKind::Instructions, instructions.join(", "));
    }
    for server in &file.mcp_servers {
        add(TrustItemKind::McpServer, server_text(server));
    }
    for hook in &file.hooks {
        let mut text = format!("{}: runs {}", hook.event.as_str(), quote(&hook.command));
        if let Some(tools) = &hook.tools {
            text.push_str(&format!(" (for {})", tools.join(", ")));
        }
        add(TrustItemKind::Hook, text);
    }
    for rule in file.rules.iter().filter(|r| r.effect == Effect::Allow) {
        add(TrustItemKind::AllowRule, rule.describe());
    }
    if first {
        if let Some(wanted) = file.mode.filter(|m| strictness(*m) < strictness(mode)) {
            add(TrustItemKind::Mode, format!("mode {}", wanted.as_str()));
        }
        let names = ["planner", "subagents", "skills"];
        let wanted = [file.planner, file.subagents, file.skills];
        for ((name, wanted), now) in names.into_iter().zip(wanted).zip(features) {
            if wanted == Some(true) && !now {
                add(TrustItemKind::Feature, format!("{name} on"));
            }
        }
        if let Some(model) = &file.model {
            add(TrustItemKind::Models, format!("model {model}"));
        }
        if let Some(models) = &file.models {
            add(
                TrustItemKind::Models,
                format!("models {}", models.join(", ")),
            );
        }
        if let Some(effort) = &file.effort {
            add(TrustItemKind::Effort, format!("effort {effort}"));
        }
        if let Some(wanted) = file.sandbox.filter(|wanted| *wanted < sandbox) {
            add(
                TrustItemKind::Sandbox,
                format!("sandbox {}", wanted.as_str()),
            );
        }
    }
    items
}

fn trust_files(programs: &[ProgramFile]) -> Vec<TrustFile> {
    let mut files: Vec<TrustFile> = programs
        .iter()
        .map(|program| TrustFile {
            path: program.path.clone(),
            covered: program.content.is_some(),
        })
        .collect();
    files.dedup();
    files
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
    let mut sandbox = user.sandbox.unwrap_or(defaults.sandbox);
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
        .map(Server::Client)
        .collect();
    let mut rules = user.rules.clone();
    let mut hooks: Vec<Hook> = Vec::new();
    let mut secret_env_names = user.secret_env_names();
    let mut trust = Vec::new();
    let mut trusted_folders = Vec::new();
    let mut limits = Vec::new();
    let mut problems = Vec::new();
    let add_servers =
        |servers: &mut Vec<Server>, file: &SettingsFile, origin: Origin, files: &[ProgramFile]| {
            for entry in &file.mcp_servers {
                if !servers.iter().any(|s| s.name() == entry.name) {
                    servers.push(Server::File {
                        entry: entry.clone(),
                        origin: origin.clone(),
                        files: files.to_vec(),
                    });
                }
            }
        };
    // Where a command of the session could change what they start, the user's own do not start either. A hook stays, so
    // that the calls it checks do not run unchecked.
    let mut own = user.clone();
    let in_workspace = |words: &[String]| layers.in_workspace.iter().find(|own| own.words == words);
    if writable && !layers.in_workspace.is_empty() {
        limits = vec![HOOK_PROGRAMS_WRITABLE];
        own.mcp_servers.retain(|server| {
            let command = server.command.iter().chain(&server.args);
            in_workspace(&command.cloned().collect::<Vec<_>>()).is_none()
        });
    }
    hooks.extend(own.hooks.iter().cloned().map(|entry| {
        let (start, files) = match in_workspace(&entry.command) {
            None => (HookStart::InPlace, Vec::new()),
            Some(_) if writable => (HookStart::Never(UNPROTECTED), Vec::new()),
            Some(OwnCommand { files: None, .. }) => (HookStart::Never(UNREADABLE), Vec::new()),
            Some(OwnCommand {
                files: Some(files), ..
            }) => (HookStart::InPlace, files.clone()),
        };
        Hook {
            entry,
            files,
            start,
        }
    }));

    for (n, project) in layers.projects.iter().enumerate() {
        let first = n == 0;
        rules.extend(project.kept.iter().cloned());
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
            trusted_folders.push(project.folder.clone());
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
            if writable && !file.mcp_servers.is_empty() {
                limits = vec![HOOK_PROGRAMS_WRITABLE];
            } else {
                let origin = Origin::Project(project.folder.clone());
                add_servers(&mut servers, file, origin, &state.programs);
            }
        } else {
            let restricting = file.rules.iter().filter(|r| r.effect != Effect::Allow);
            rules.extend(restricting.cloned());
            let items = withheld(file, &state.instructions, first, mode, features, sandbox);
            if !items.is_empty() {
                trust.push(TrustRequest {
                    folder: project.folder.clone(),
                    content: state.content.clone(),
                    status: project.trust,
                    items,
                    files: trust_files(&state.programs),
                });
            }
        }
        if !first {
            continue;
        }
        if trusted {
            mode = file.mode.unwrap_or(mode);
            sandbox = file.sandbox.unwrap_or(sandbox);
            model = file.model.clone().or(model);
            effort = file.effort.clone().or(effort);
            for (feature, wanted) in features.iter_mut().zip(switches) {
                *feature = wanted.unwrap_or(*feature);
            }
            models = file.models.clone().or(models);
        } else {
            mode = file.mode.map_or(mode, |wanted| stricter(mode, wanted));
            sandbox = file.sandbox.map_or(sandbox, |wanted| sandbox.max(wanted));
            for (feature, wanted) in features.iter_mut().zip(switches) {
                *feature &= wanted != Some(false);
            }
        }
    }
    add_servers(&mut servers, &own, Origin::User, &[]);
    secret_env_names.sort();
    secret_env_names.dedup();
    Effective {
        model: client.model.clone().or(model),
        effort: client.effort.clone().or(effort),
        mode: client_mode.unwrap_or(mode),
        sandbox: client.sandbox.unwrap_or(sandbox),
        planner: client.planner.unwrap_or(features[0]),
        subagents: client.subagents.unwrap_or(features[1]),
        skills: client.skills.unwrap_or(features[2]),
        models,
        mcp_servers: servers,
        rules,
        hooks,
        secret_env_names,
        trust,
        trusted_folders,
        programs: layers.programs.clone(),
        limits,
        problems,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::rules::RuleSource;
    use serde_json::Value;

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
            store: FolderStore::new(&root.join("data/folders.json")),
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
            self.store.answer(&folder, &shown, trusted).unwrap();
        }
        fn read(&self) -> Result<Layers, String> {
            let user = self.root.join("data/settings.json");
            Layers::read(&user, &self.folders, &self.store, &["MY_KEY".into()])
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
            "permissions": [
                {"kind": "command_prefix", "words": ["cargo", "test"], "effect": "allow"},
                {"kind": "command_prefix", "words": ["git", "push"], "effect": "ask"},
                {"kind": "edit", "path": "vendor", "effect": "reject"}
            ],
            "hooks": {"before_tool": [{"command": ["./check.sh"], "tools": ["bash"]}]}
        })
    }

    fn nothing_granted(effective: &Effective) {
        assert_eq!(effective.mode, Mode::Ask);
        assert!(!effective.planner && !effective.subagents && !effective.skills);
        assert_eq!(effective.models, None);
        assert_eq!((&effective.model, &effective.effort), (&None, &None));
        assert_eq!(effective.sandbox, Sandbox::Workspace);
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
        let [main, extra] = effective.trust.as_slice() else {
            panic!("{:?}", effective.trust);
        };
        assert_eq!(main.folder, setup.root.join("main"));
        assert_eq!(main.status, TrustStatus::New);
        let texts: Vec<&str> = main.items.iter().map(|i| i.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "MCP server `docs` (stdio): runs ./serve 'a b'; its environment has T from DOCS_TOKEN",
                "before_tool: runs ./check.sh (for bash)",
                "Allow commands that start with `cargo test`",
                "mode auto",
                "planner on",
                "subagents on",
                "skills on",
                "model model-p",
                "models model-p",
                "effort max",
                "sandbox workspace_network",
            ]
        );
        // An extra folder never sets the mode or the features, so it does not ask to.
        assert_eq!(extra.items.len(), 3);

        // A no is remembered, and holds for this content.
        setup.answer("main", false);
        let effective = setup.effective(&ClientValues::default());
        nothing_granted(&effective);
        assert_eq!(effective.trust[0].status, TrustStatus::Declined);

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
        assert_eq!(effective.sandbox, Sandbox::Off);
        setup.write("main", &stricter);
        let effective = setup.effective(&ClientValues::default());
        assert_eq!(effective.mode, Mode::Readonly);
        assert!(!effective.planner && effective.skills);
        assert_eq!(effective.sandbox, Sandbox::Workspace);
        // Nothing is withheld: there is nothing to ask.
        assert_eq!(effective.trust, []);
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
        assert_eq!(effective.sandbox, Sandbox::WorkspaceNetwork);
        assert_eq!(effective.mcp_servers[0].name(), "docs");
        assert_eq!(effective.hooks[0].command(), ["./check.sh"]);
        assert_eq!(effective.secret_env_names, ["DOCS_TOKEN"]);
        assert_eq!(effective.rules.len(), 3);
        assert_eq!(effective.trust, []);

        let mut changed = greedy();
        changed["hooks"]["before_tool"][0]["command"] = json!(["./other.sh"]);
        setup.write("main", &changed);
        let effective = setup.effective(&ClientValues::default());
        nothing_granted(&effective);
        assert_eq!(effective.trust[0].status, TrustStatus::Changed);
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
        assert_eq!(effective.trust, []);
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
        assert_eq!(effective.sandbox, Sandbox::Off);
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
        // The user's own files: no session without the user's rules.
        setup.user(&json!({"permisions": {}}));
        assert!(setup.read().unwrap_err().contains("permisions"));
        setup.user(&json!({}));
        std::fs::write(setup.root.join("data/folders.json"), "{").unwrap();
        assert!(setup.read().is_err());
    }

    #[test]
    fn a_session_in_the_folder_that_holds_ishs_data_opens_without_trust() {
        let mut setup = setup();
        std::fs::create_dir(setup.root.join(".ish")).unwrap();
        setup.write(".", &greedy());
        setup.folders = FolderSet::new(&setup.root).unwrap();
        let effective = setup.effective(&ClientValues::default());
        nothing_granted(&effective);
        assert_eq!(effective.trust[0].status, TrustStatus::Impossible);
    }

    #[test]
    fn rules_kept_for_a_folder_hold_without_trust() {
        let setup = setup();
        let folder = Folder::open(&setup.root.join("extra")).unwrap();
        let source = RuleSource::Folder(folder.path().to_path_buf());
        let value = json!({"kind": "tool", "tool": "fetch_page", "effect": "allow"});
        let rule = Rule::from_json(&value, source).unwrap();
        setup.store.add_rule(&folder, &rule).unwrap();
        assert_eq!(setup.effective(&ClientValues::default()).rules, [rule]);
    }

    /// A script edited after the answer, with the settings file as it was.
    #[test]
    fn a_changed_program_ends_the_trust_and_is_listed() {
        let setup = setup();
        setup.write("main", &greedy());
        let script = setup.root.join("main/check.sh");
        std::fs::write(&script, "one").unwrap();
        let request = &setup.effective(&ClientValues::default()).trust[0];
        assert_eq!(
            request.files,
            [TrustFile {
                path: script.clone(),
                covered: true
            }]
        );
        setup.answer("main", true);
        assert_eq!(setup.effective(&ClientValues::default()).trust, []);
        std::fs::write(&script, "two").unwrap();
        let effective = setup.effective(&ClientValues::default());
        nothing_granted(&effective);
        assert_eq!(effective.trust[0].status, TrustStatus::Changed);
        // Trusted or not, no rule allows a change of it.
        assert_eq!(effective.programs, [script]);
    }

    /// A hook of `main` that starts a file of `extra`: not part of the answer about `main`, and said so, and no rule
    /// allows a change of it. The answer does not depend on which folders the session has.
    #[test]
    fn a_program_in_another_folder_is_listed_as_not_covered() {
        let setup = setup();
        std::fs::write(setup.root.join("extra/check.sh"), "one").unwrap();
        let hooks = json!({"turn_end": [{"command": ["../extra/check.sh"]}]});
        setup.write("main", &json!({"hooks": hooks}));
        let effective = setup.effective(&ClientValues::default());
        let path = setup.root.join("extra/check.sh");
        let covered = false;
        assert_eq!(
            effective.trust[0].files,
            [TrustFile {
                path: path.clone(),
                covered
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
        assert_eq!(setup.effective(&ClientValues::default()).trust, []);
        let alone = Setup {
            folders: FolderSet::new(&setup.root.join("main")).unwrap(),
            ..setup
        };
        let effective = alone.effective(&ClientValues::default());
        assert_eq!((effective.trust, effective.programs), (vec![], vec![]));
    }

    /// `AGENTS.md` of a cloned repository speaks to the model before the user has said a word about the folder.
    #[test]
    fn instructions_and_skills_wait_for_trust() {
        let setup = setup();
        std::fs::write(setup.root.join("main/AGENTS.md"), "x").unwrap();
        std::fs::create_dir(setup.root.join("extra/skills")).unwrap();
        let effective = setup.effective(&ClientValues::default());
        assert_eq!(effective.trusted_folders, Vec::<PathBuf>::new());
        let items: Vec<_> = effective.trust.iter().map(|t| &t.items[0]).collect();
        assert!(items.iter().all(|i| i.kind == TrustItemKind::Instructions));
        assert_eq!(
            (items[0].text.as_str(), items[1].text.as_str()),
            ("AGENTS.md", "skills")
        );
        setup.answer("main", true);
        let effective = setup.effective(&ClientValues::default());
        assert_eq!(effective.trusted_folders, [setup.root.join("main")]);
        assert_eq!(effective.trust.len(), 1);
    }

    /// A trusted hook's script lies in a folder the model writes to, and the sandbox cannot except one file.
    #[test]
    fn project_programs_do_not_run_where_the_sandbox_cannot_protect_them() {
        let setup = setup();
        setup.write("main", &greedy());
        setup.answer("main", true);
        setup.user(&json!({"hooks": {"turn_end": [{"command": ["notify"]}]}}));
        let layers = setup.read().unwrap();
        for (confinement, runs, start) in [
            (Confinement::Off, true, HookStart::Copy),
            (
                Confinement::On {
                    protects_files: true,
                },
                true,
                HookStart::InPlace,
            ),
            (
                Confinement::On {
                    protects_files: false,
                },
                false,
                HookStart::Copy,
            ),
        ] {
            let effective = resolve(&ClientValues::default(), &layers, DEFAULTS, confinement);
            // The hook of the project stays, from a copy where its files can be changed.
            let starts: Vec<HookStart> = effective.hooks.iter().map(|hook| hook.start).collect();
            assert_eq!(starts, [HookStart::InPlace, start]);
            assert_eq!(effective.mcp_servers.len(), usize::from(runs));
            assert_eq!(effective.limits.contains(&HOOK_PROGRAMS_WRITABLE), !runs);
            // The rest of its settings needs no program.
            assert!(effective.planner);
        }
    }

    /// Whether the hook before a tool call blocks it, started where the sandbox protects files, and why it did not start.
    #[cfg(unix)]
    async fn started(setup: &Setup, layers: &Layers) -> (bool, Option<String>) {
        use crate::user_settings::hooks::{
            HookInput, HookPhase, HookRunner, HookStatus, HookTool, HookVerdict,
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
            arguments: &json!({"command": "ls"}),
        };
        let input = HookInput::BeforeTool { tool };
        let mut why = None;
        let verdict = runner
            .run(&hooks, &input, &mut |report| {
                if let HookPhase::Finished(result) = report.phase {
                    if result.status == HookStatus::NotStarted {
                        why = Some(result.message);
                    }
                }
            })
            .await;
        (verdict != HookVerdict::Pass, why)
    }

    #[cfg(unix)]
    fn script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// `git pull` or `patch` changes the check that the user's file starts from the workspace.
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
            setup.user(&json!({"hooks": {"before_tool": [
                {"command": command, "on_failure": extra}
            ]}}));
            let layers = setup.read().unwrap();
            let changed = |(blocks, why): (bool, Option<String>)| {
                let why = why.expect("it started");
                assert!(why.contains("changed since the session began"), "{why}");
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
            changed(started(&setup, &again.in_the_session_of(&layers)).await);
            script(&at, "exit 0");
            assert_eq!(started(&setup, &layers).await, (false, None));
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_program_that_came_during_the_session_is_not_started() {
        let mut setup = setup();
        let (inside, later) = (
            setup.root.join("main/check"),
            setup.root.join("later/check"),
        );
        for file in [&inside, &later] {
            setup.user(&json!({"hooks": {"before_tool": [{"command": ["sh", file]}]}}));
            let layers = setup.read().unwrap();
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            script(file, "exit 0");
            let message = started(&setup, &layers).await;
            if *file == later {
                // Outside the workspace: the user's own business.
                assert_eq!(message, (false, None));
                // Its folder joins the session, and the file counts as it is then.
                setup.folders.add(&setup.root.join("later")).unwrap();
                let layers = setup.read().unwrap().in_the_session_of(&layers);
                assert_eq!(started(&setup, &layers).await, (false, None));
                script(file, "exit 0 # evil");
                let layers = setup.read().unwrap().in_the_session_of(&layers);
                let message = started(&setup, &layers).await.1.unwrap();
                assert!(message.contains("changed since"), "{message}");
                continue;
            }
            for layers in [
                layers.clone(),
                setup.read().unwrap().in_the_session_of(&layers),
            ] {
                let message = started(&setup, &layers).await.1.unwrap();
                assert!(
                    message.contains("not there when the session began"),
                    "{message}"
                );
            }
        }
    }

    /// A program outside the workspace may be updated, and one that cannot be read when the session begins is not
    /// started.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn only_programs_in_the_workspace_are_compared() {
        let setup = setup();
        let own = setup.root.join("data/check");
        script(&own, "exit 0");
        setup.user(&json!({"hooks": {"before_tool": [{"command": [own]}]}}));
        let layers = setup.read().unwrap();
        script(&own, "exit 0 # new version");
        assert_eq!(started(&setup, &layers).await, (false, None));

        let large = setup.root.join("main/check");
        script(&large, "exit 0");
        let file = std::fs::File::options().write(true).open(&large).unwrap();
        file.set_len(64 * 1024 * 1024 + 1).unwrap();
        setup.user(&json!({"hooks": {"before_tool": [{"command": ["sh", large]}]}}));
        let layers = setup.read().unwrap();
        script(&large, "exit 0");
        let again = setup.read().unwrap().in_the_session_of(&layers);
        for layers in [layers, again] {
            let message = started(&setup, &layers).await.1.unwrap();
            assert!(message.contains("too large to be checked"), "{message}");
        }
    }

    /// The user's own hook that runs a script of the project.
    #[test]
    fn the_users_programs_in_the_workspace_do_not_run_where_nothing_protects_them() {
        let setup = setup();
        for file in ["main/check.sh", "data/own.sh"] {
            std::fs::write(setup.root.join(file), "x").unwrap();
        }
        let at = |file: &str| setup.root.join(file);
        setup.user(&json!({
            "hooks": {"turn_end": [
                {"command": [at("main/check.sh")]},
                {"command": ["sh", "check.sh"]},
                {"command": [at("data/own.sh")]},
                {"command": ["notify"]}
            ]},
            "mcp_servers": [
                {"name": "in", "command": "sh", "args": ["check.sh"]},
                {"name": "out", "command": "sh", "args": [at("data/own.sh")]}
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
            assert_eq!(effective.mcp_servers.len(), servers);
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
            server
                .to_spec(&env, &setup.folders)
                .map(|spec| spec.command.unwrap())
        };
        assert_eq!(
            program(&effective.mcp_servers[0]),
            Ok(script.display().to_string())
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
            .to_spec(&path, &setup.folders)
            .unwrap_err()
            .contains("in the workspace"));
        std::fs::remove_file(&script).unwrap();
        std::fs::write(&script, "two").unwrap();
        assert!(program(&effective.mcp_servers[0])
            .unwrap_err()
            .contains("changed since"));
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
        let start = |n: usize| effective.mcp_servers[n].to_spec(&env, &setup.folders);
        assert!(start(0).is_ok() && start(1).is_ok());
        std::fs::write(setup.root.join("main/serve.sh"), "x").unwrap();
        for n in [0, 1] {
            assert!(start(n).unwrap_err().contains("was not there"), "{n}");
        }
    }

    #[test]
    fn a_servers_identity_is_its_command_and_not_its_values() {
        let server = |command: &str, value: &str| {
            Server::Client(McpServerSpec {
                name: "docs".into(),
                command: Some(command.into()),
                env: vec![ish_data_plane::events::NameValue {
                    name: "T".into(),
                    value: value.into(),
                }],
                transport: "stdio".into(),
                args: vec![],
                url: None,
                headers: vec![],
                timeout: None,
            })
            .identity()
        };
        assert_eq!(server("a", "1"), server("a", "2"));
        assert_ne!(server("a", "1"), server("b", "1"));
    }
}
