//! Containers on this machine as sandboxes, through the installed `docker` or `podman` command.
//!
//! A container is made at its first use and lives as long as its session, or as its `Sandbox` outside a session. It
//! starts without network, host environment, capabilities or folders of this machine; what it gets is what the
//! application names. Whatever goes wrong with the engine is an error of the call: nothing here runs a command of
//! the agent on this machine.

use super::engine::{Done, Engine, Facts, FILE_MAX_BYTES};
use super::records::{Held, Records};
use super::script::{self, quote};
use super::{
    BackendCommand, BackendError, BackendOutput, FileError, SandboxBackend, SandboxPlaces,
    SeparateSandbox, SeparateSettings, Upload,
};
use crate::file_tools::short_id;
use async_trait::async_trait;
use ish_data_plane::events::{ConfinementBackend, SandboxLimit, SandboxMode, SandboxState};
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{watch, Notify};

/// The label that names the installation a container belongs to.
const LABEL: &str = "io.github.ish-harness.installation";
/// The label that names the session a container belongs to.
const SESSION_LABEL: &str = "io.github.ish-harness.session";
/// How long another sandbox of the session has to start the container it just made.
const THEIR_START: Duration = Duration::from_secs(10);
/// How long a question to the engine may take.
const ENGINE_ANSWER: Duration = Duration::from_secs(60);
/// How long moving one file may take.
const FILE_WORK: Duration = Duration::from_secs(300);
/// The user a container runs as when nothing names another.
const PLAIN_USER: &str = "1000:1000";
/// Variables the engine's own settings may put into every container; none is wanted.
const PROXY_VARIABLES: [&str; 5] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "FTP_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
];
/// What a writable folder keeps read-only: settings and programs that something on this machine runs later.
const PROTECTED: [&str; 4] = [".ish", ".git/config", ".git/config.worktree", ".git/hooks"];

/// Which engine drives the containers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EngineKind {
    Docker,
    Podman,
}

impl EngineKind {
    pub fn name(self) -> &'static str {
        match self {
            EngineKind::Docker => "docker",
            EngineKind::Podman => "podman",
        }
    }

    pub fn from_name(name: &str) -> Result<Self, String> {
        match name {
            "docker" => Ok(EngineKind::Docker),
            "podman" => Ok(EngineKind::Podman),
            other => Err(format!(
                "engine must be 'docker' or 'podman', not '{other}'"
            )),
        }
    }
}

/// A folder or file of this machine a container sees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mount {
    pub source: PathBuf,
    /// Where it lies inside: an absolute path.
    pub target: String,
    pub writable: bool,
}

/// What a container is made with.
#[derive(Clone, Debug)]
pub struct ContainerOptions {
    pub image: String,
    /// `None`: docker, else podman, whichever is installed.
    pub engine: Option<EngineKind>,
    pub network: bool,
    /// Zero: no limit, here and below.
    pub memory_bytes: u64,
    /// `None`: 2, or what the engine has when that is less.
    pub cpus: Option<f64>,
    pub max_processes: u64,
    /// `None`: the image's user when that is not root, else a plain one.
    pub user: Option<String>,
    pub environment: BTreeMap<String, String>,
    pub mounts: Vec<Mount>,
    /// The folders of each session are folders of this machine, mounted at their own paths.
    pub mount_workspace: bool,
    /// Whether a session may change its folders mounted that way.
    pub workspace_writable: bool,
    pub working_dir: String,
    /// One container for each session; else one for all.
    pub per_session: bool,
    /// Zero: never stopped for being idle.
    pub idle_timeout: Duration,
    pub start_timeout: Duration,
}

impl ContainerOptions {
    pub fn new(image: impl Into<String>) -> Self {
        ContainerOptions {
            image: image.into(),
            engine: None,
            network: false,
            memory_bytes: 2 * 1024 * 1024 * 1024,
            cpus: None,
            max_processes: 512,
            user: None,
            environment: BTreeMap::new(),
            mounts: Vec::new(),
            mount_workspace: false,
            workspace_writable: true,
            working_dir: "/workspace".into(),
            per_session: true,
            idle_timeout: Duration::from_secs(1800),
            start_timeout: Duration::from_secs(600),
        }
    }

    /// The options with every path settled, or what is wrong with them.
    fn checked(mut self, private: &[PathBuf]) -> Result<Self, String> {
        // An image that starts with a dash would be read as an option of the engine.
        let plain = |c: char| !c.is_whitespace() && !c.is_control();
        if self.image.is_empty() || self.image.starts_with('-') || !self.image.chars().all(plain) {
            return Err(format!(
                "image must name a container image, not '{}'",
                self.image
            ));
        }
        if self.memory_bytes != 0 && self.memory_bytes < 6 * 1024 * 1024 {
            return Err("memory_bytes must be at least 6291456 (6 MiB), or 0 for no limit".into());
        }
        if let Some(cpus) = self.cpus {
            if !cpus.is_finite() || cpus < 0.0 || (cpus != 0.0 && cpus < 0.01) {
                return Err("cpus must be a number of at least 0.01, or 0 for no limit".into());
            }
        }
        if self.mount_workspace && !self.per_session {
            return Err(
                "mount_workspace needs the scope 'session': one container for all has the folders of none".into(),
            );
        }
        if self.start_timeout.is_zero() {
            return Err("start_timeout must be greater than 0".into());
        }
        if let Some(user) = &self.user {
            let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':');
            if user.is_empty() || user.starts_with('-') || !user.chars().all(plain) {
                return Err(format!(
                    "user must be a name or a number, with ':' and a group if wanted, not '{user}'"
                ));
            }
        }
        self.working_dir = super::path::checked("working_dir", &self.working_dir)?;
        if self.working_dir == "/" {
            return Err("working_dir must be a folder below '/'".into());
        }
        for (name, value) in &self.environment {
            let first = name.chars().next().unwrap_or('0');
            if first.is_ascii_digit()
                || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                return Err(format!(
                    "environment holds '{name}', which is no name of a variable"
                ));
            }
            if value.contains('\0') {
                return Err(format!("the value of {name} holds a NUL character"));
            }
            if crate::shell::STANDARD_SECRET_VARIABLES
                .iter()
                .any(|secret| secret.eq_ignore_ascii_case(name))
            {
                return Err(format!(
                    "environment must not hold {name}: ish reads a key from it, and keys stay outside a sandbox"
                ));
            }
        }
        let mut targets = HashSet::new();
        let refused = refused_sources(private);
        for mount in &mut self.mounts {
            mount.target = super::path::checked("a mount's target", &mount.target)?;
            if mount.target == "/" {
                return Err("a mount's target must be a path below '/'".into());
            }
            if super::path::within(script::STATE_DIR, &mount.target)
                || super::path::within(&mount.target, script::STATE_DIR)
            {
                return Err(format!(
                    "a mount's target must not be '{}': ish keeps its own files at '{}'",
                    mount.target,
                    script::STATE_DIR
                ));
            }
            if !targets.insert(mount.target.clone()) {
                return Err(format!("two mounts have the target '{}'", mount.target));
            }
            mount.source = checked_source(&mount.source, &refused)?;
        }
        Ok(self)
    }
}

/// A place no container gets, and what it is.
struct Refused {
    path: PathBuf,
    what: &'static str,
    /// What lies in it is refused too.
    inside: bool,
}

/// The real path of a mount's source, or why it cannot be one.
fn checked_source(source: &Path, refused: &[Refused]) -> Result<PathBuf, String> {
    let given = source.display();
    let unusable = |e: std::io::Error| format!("the mount source '{given}' cannot be used: {e}");
    let real = ish_data_plane::paths::canonicalize(source).map_err(unusable)?;
    let kind = std::fs::metadata(&real).map_err(unusable)?;
    if !kind.is_dir() && !kind.is_file() {
        return Err(format!(
            "the mount source '{given}' is neither a folder nor a file"
        ));
    }
    if real.parent().is_none() {
        return Err(format!(
            "the mount source '{given}' is a whole file system; name a folder in it"
        ));
    }
    for place in refused {
        if place.path.starts_with(&real) || (place.inside && real.starts_with(&place.path)) {
            return Err(format!(
                "the mount source '{given}' would give the sandbox {}: '{}'",
                place.what,
                place.path.display()
            ));
        }
    }
    Ok(real)
}

const KEPT: &str = "the files ish keeps for you";

/// The places of this machine no container gets, as far as they are there; ish's own ones in any case.
fn refused_sources(private: &[PathBuf]) -> Vec<Refused> {
    let mut found = Vec::new();
    let mut add = |path: PathBuf, what: &'static str, inside: bool| {
        // The place it is reached by and the place it lies in.
        let real = ish_data_plane::paths::canonicalize(&path).ok();
        if real.is_none() && what == KEPT {
            // It may be made while a container runs: its place is refused from the start.
            let path = crate::confine::settled(&path);
            found.push(Refused { path, what, inside });
        } else if real.is_some() {
            let named = path
                .parent()
                .and_then(|folder| ish_data_plane::paths::canonicalize(folder).ok())
                .zip(path.file_name())
                .map(|(folder, name)| folder.join(name));
            for path in real.into_iter().chain(named) {
                found.push(Refused { path, what, inside });
            }
        }
    };
    for place in private {
        add(place.clone(), KEPT, true);
    }
    if let Some(data) = super::records::data_dir() {
        add(data, KEPT, true);
    }
    for keys in crate::confine::key_paths(&crate::shell::process_environment()) {
        add(keys, "your keys and logins", true);
    }
    let mut homes: Vec<PathBuf> = ["HOME", "USERPROFILE"]
        .iter()
        .filter_map(std::env::var_os)
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .collect();
    homes.dedup();
    for home in &homes {
        add(home.join(".ish"), "the settings of ish", true);
        for socket in [".docker/run/docker.sock", ".docker/desktop/docker.sock"] {
            add(home.join(socket), "the container engine's socket", true);
        }
        let profiles = std::fs::read_dir(home.join(".colima"));
        for profile in profiles.into_iter().flatten().flatten() {
            let socket = profile.path().join("docker.sock");
            add(socket, "the container engine's socket", true);
        }
        let machine = home.join(".local/share/containers/podman/machine");
        add(machine, "the container engine's socket", true);
        add(home.clone(), "your whole home folder", false);
    }
    let mut sockets: Vec<PathBuf> = [
        "/var/run/docker.sock",
        "/run/podman/podman.sock",
        "/var/run/podman/podman.sock",
        "/run/containerd/containerd.sock",
    ]
    .map(PathBuf::from)
    .to_vec();
    for name in ["DOCKER_HOST", "CONTAINER_HOST"] {
        sockets.extend(
            std::env::var(name)
                .ok()
                .and_then(|host| host.strip_prefix("unix://").map(PathBuf::from)),
        );
    }
    let run = std::env::var_os("XDG_RUNTIME_DIR").filter(|folder| !folder.is_empty());
    if let Some(run) = run.map(PathBuf::from) {
        sockets.push(run.join("docker.sock"));
        sockets.push(run.join("podman").join("podman.sock"));
    }
    for socket in sockets {
        add(socket, "the container engine's socket", true);
    }
    found
}

/// The mounts with the read-only ones over what a writable folder keeps protected, each after the folder it lies in.
fn with_protected(mounts: &[Mount]) -> Vec<Mount> {
    let mut all = Vec::new();
    for mount in mounts {
        all.push(mount.clone());
        if !mount.writable {
            continue;
        }
        // The folder may itself be the `.git` of a repository.
        let own = mount.source.join("HEAD").is_file() && mount.source.join("objects").is_dir();
        let git = ["config", "config.worktree", "hooks"];
        let names = PROTECTED.into_iter().chain(git.into_iter().filter(|_| own));
        for name in names {
            let source = mount.source.join(name);
            // A link would be followed on this machine; what it leads to is not in this folder.
            let there = std::fs::symlink_metadata(&source)
                .is_ok_and(|kind| kind.is_file() || kind.is_dir());
            if there {
                all.push(Mount {
                    source,
                    target: format!("{}/{name}", mount.target),
                    writable: false,
                });
            }
        }
    }
    all
}

/// What a writable folder cannot keep read-only, as the limit it is.
const OPEN_GIT: &str = "git";
const OPEN_ISH: &str = "ish";

fn is_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|kind| kind.is_dir())
}

fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|kind| kind.is_symlink())
}

/// Whether the folder is a git folder itself: that of a repository a linked worktree shares, or a bare one.
fn is_git_folder(folder: &Path) -> bool {
    folder.join("HEAD").is_file() && folder.join("objects").is_dir()
}

/// The empty folders a writable mount needs so that they can be mounted read-only, and are not there: `.ish`, and
/// the `hooks` of its git folder.
fn missing_folders(mounts: &[Mount]) -> Vec<PathBuf> {
    let mut wanted = Vec::new();
    for mount in mounts.iter().filter(|mount| mount.writable) {
        let source = &mount.source;
        if !is_dir(source) {
            continue;
        }
        if is_git_folder(source) {
            wanted.push(source.join("hooks"));
            continue;
        }
        wanted.push(source.join(".ish"));
        if is_dir(&source.join(".git")) {
            wanted.push(source.join(".git/hooks"));
        }
    }
    wanted.retain(|folder| std::fs::symlink_metadata(folder).is_err());
    wanted
}

/// What of the writable mounts no container keeps read-only, though `sandbox.limits` names it for any: a protected
/// name that is a link, which a command can put another thing in place of, and the settings and hooks of a git
/// repository that is not there yet. `.ish` and the hooks of a repository that is there are made before the start.
fn open_in(mounts: &[Mount]) -> Vec<&'static str> {
    let (mut git, mut ish) = (false, false);
    for mount in mounts.iter().filter(|mount| mount.writable) {
        let source = &mount.source;
        if !is_dir(source) {
            continue;
        }
        let folder = if is_git_folder(source) {
            source.clone()
        } else {
            let own = source.join(".ish");
            ish |= is_link(&own) || own.is_file();
            source.join(".git")
        };
        git |= !is_dir(&folder)
            || ["config", "config.worktree", "hooks"]
                .iter()
                .any(|name| is_link(&folder.join(name)))
            || !folder.join("config").is_file();
    }
    let open = [(git, OPEN_GIT), (ish, OPEN_ISH)];
    open.into_iter()
        .filter_map(|(open, name)| open.then_some(name))
        .collect()
}

/// The protected names of the writable mounts that nothing on this machine has now.
fn absent_names(mounts: &[Mount]) -> Vec<PathBuf> {
    let mut absent = Vec::new();
    for mount in mounts.iter().filter(|mount| mount.writable) {
        let git = ["config", "config.worktree", "hooks"];
        let own = is_git_folder(&mount.source);
        let names = PROTECTED.into_iter().chain(git.into_iter().filter(|_| own));
        absent.extend(names.map(|name| mount.source.join(name)));
    }
    absent.retain(|path| std::fs::symlink_metadata(path).is_err());
    absent
}

/// `KEY=VALUE` pairs of a mount as the engine reads them: comma-separated, quoted where a value holds a comma.
fn mount_argument(mount: &Mount) -> String {
    let field = |text: String| {
        if text.contains([',', '"']) {
            format!("\"{}\"", text.replace('"', "\"\""))
        } else {
            text
        }
    };
    let mut fields = vec![
        "type=bind".to_string(),
        field(format!("source={}", mount.source.display())),
        field(format!("target={}", mount.target)),
    ];
    if !mount.writable {
        fields.push("readonly".into());
    }
    fields.join(",")
}

/// What is settled about a container when it starts.
struct Start<'a> {
    name: &'a str,
    installation: &'a str,
    session: Option<&'a str>,
    kind: EngineKind,
    facts: Facts,
    user: &'a str,
    /// Podman without root: the user inside is mapped to the one outside.
    keep_id: bool,
}

/// The arguments that make and start a container.
fn run_arguments(options: &ContainerOptions, start: &Start<'_>) -> Vec<String> {
    let mut arguments: Vec<String> = vec!["run".into(), "--detach".into()];
    if start.kind == EngineKind::Docker {
        arguments.push("--init".into());
    }
    let mut add = |name: &str, value: String| {
        arguments.push(name.to_string());
        arguments.push(value);
    };
    add("--name", start.name.into());
    add("--label", format!("{LABEL}={}", start.installation));
    if let Some(session) = start.session {
        add("--label", format!("{SESSION_LABEL}={session}"));
    }
    add(
        "--network",
        if options.network { "bridge" } else { "none" }.into(),
    );
    if options.memory_bytes != 0 {
        add("--memory", options.memory_bytes.to_string());
        add("--memory-swap", options.memory_bytes.to_string());
    }
    let cpus = options
        .cpus
        .unwrap_or(f64::from(start.facts.cpus.clamp(1, 2)));
    if cpus != 0.0 {
        add("--cpus", cpus.to_string());
    }
    if options.max_processes != 0 {
        add("--pids-limit", options.max_processes.to_string());
    } else {
        // Podman has a limit of its own otherwise.
        add("--pids-limit", "-1".into());
    }
    add("--cap-drop", "ALL".into());
    add("--security-opt", "no-new-privileges".into());
    if start.facts.selinux && !options.mounts.is_empty() {
        // The user's own files are never given another label.
        add("--security-opt", "label=disable".into());
    }
    if start.keep_id {
        add("--userns", "keep-id".into());
    }
    add("--user", start.user.into());
    // Each command goes to its own folder. Podman starts no container in a folder that is not there, and Docker would make
    // it as root's, in a writable mount too.
    add("--workdir", "/".into());
    for name in PROXY_VARIABLES {
        add("--env", format!("{name}="));
        add("--env", format!("{}=", name.to_ascii_lowercase()));
    }
    for mount in with_protected(&options.mounts) {
        add("--mount", mount_argument(&mount));
    }
    add("--entrypoint", "sh".into());
    arguments.push(options.image.clone());
    arguments.push("-c".into());
    let idle = options.idle_timeout.as_secs_f64().ceil() as u64;
    arguments.push(script::wait(idle));
    arguments
}

/// What the engine has to put so that `folder` is there and the user's, when `there` is the first folder on its way that
/// exists: the parent and the name of each. `folder` itself when it exists.
fn folders_to_put<'a>(there: &str, folder: &'a str) -> Vec<(&'a str, &'a str)> {
    let mut found = Vec::new();
    let mut at = folder;
    // (A folder that exists is put once, and nothing above it.)
    while at != "/" && (at != there || (there == folder && found.is_empty())) {
        let (parent, name) = super::path::split(at);
        found.push((parent, name));
        if there == folder {
            break;
        }
        at = parent;
    }
    found.reverse();
    found
}

/// A tar archive that holds the folder `name` of `user` and nothing else. `None` when the name does not fit in one.
fn folder_archive(name: &str, user: u32, group: u32) -> Option<Vec<u8>> {
    let mut header = vec![0u8; 512];
    let mut put = |at: usize, text: String, room: usize| {
        (text.len() <= room).then(|| header[at..at + text.len()].copy_from_slice(text.as_bytes()))
    };
    put(0, format!("{name}/"), 100)?;
    put(100, "0000755".into(), 7)?;
    put(108, format!("{user:07o}"), 7)?;
    put(116, format!("{group:07o}"), 7)?;
    put(124, "00000000000".into(), 11)?;
    put(136, "00000000000".into(), 11)?;
    put(148, "        ".into(), 8)?;
    put(156, "5".into(), 1)?;
    put(257, "ustar".into(), 5)?;
    put(263, "00".into(), 2)?;
    let sum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    // Two empty blocks end an archive.
    header.resize(3 * 512, 0);
    Some(header)
}

/// The arguments that run a shell text, which comes on the standard input, in container `name`.
fn exec_arguments(name: &str) -> Vec<String> {
    let mut arguments: Vec<String> = ["exec", "--interactive"].map(String::from).to_vec();
    // Read whole before it runs, so no command of the text takes the rest of it as its input.
    arguments.extend(["--workdir", "/", name, "sh", "-c", "eval \"$(cat)\""].map(String::from));
    arguments
}

/// The variables of every command, as shell text. They are sent as input, so no process list shows them.
fn environment(options: &ContainerOptions) -> String {
    let mut all = BTreeMap::new();
    all.insert("HOME".to_string(), script::HOME_DIR.to_string());
    if !options.environment.contains_key("GIT_CONFIG_COUNT") && !options.mounts.is_empty() {
        // The files of a mount may belong to another user than the container's.
        all.insert("GIT_CONFIG_COUNT".into(), options.mounts.len().to_string());
        for (at, mount) in options.mounts.iter().enumerate() {
            all.insert(format!("GIT_CONFIG_KEY_{at}"), "safe.directory".into());
            all.insert(format!("GIT_CONFIG_VALUE_{at}"), mount.target.clone());
        }
    }
    all.extend(options.environment.clone());
    all.iter()
        .map(|(name, value)| format!("export {name}={}\n", quote(value)))
        .collect()
}

/// The options that make a container what it is, in a form no later version reads or writes otherwise: a session's
/// container is found again by it. Another form gets another number.
fn described(options: &ContainerOptions) -> String {
    let mounts: Vec<_> = options
        .mounts
        .iter()
        .map(|mount| {
            serde_json::json!([mount.source.to_string_lossy(), mount.target, mount.writable])
        })
        .collect();
    serde_json::json!([
        1,
        options.image,
        options.engine.map(|kind| kind.name()),
        options.network,
        options.memory_bytes,
        options.cpus,
        options.max_processes,
        options.user,
        options.environment,
        mounts,
        options.working_dir,
    ])
    .to_string()
}

/// What all containers of one `Sandbox` share.
#[derive(Debug)]
struct Shared {
    base: Arc<Made>,
    /// Folders and files of the caller no container gets.
    private: Vec<PathBuf>,
    /// Found at the first use, and again when a session's commands can by now write where it lies.
    engine: Mutex<Option<Engine>>,
    /// A test's own, wherever it lies.
    #[cfg(any(test, feature = "test-hooks"))]
    given: OnceLock<Engine>,
    /// Where ish keeps what it knows about containers; the user's own unless a test names another.
    records: OnceLock<Records>,
    /// Whether the engine labels files for SELinux, which ish switches off for a container with mounts.
    labels: OnceLock<bool>,
    closed: AtomicBool,
}

/// What one container is made with.
#[derive(Debug)]
struct Made {
    options: ContainerOptions,
    /// Part of the name of a session's container, so other options make another container.
    fingerprint: String,
}

impl Made {
    fn with(options: ContainerOptions, private: &[PathBuf]) -> Result<Self, String> {
        let options = options.checked(private)?;
        for mount in options.mounts.iter().filter(|mount| mount.writable) {
            crate::own_program::containers_write_in(&mount.source);
        }
        let fingerprint = digest(&described(&options));
        Ok(Made {
            options,
            fingerprint,
        })
    }
}

/// The sandbox of a session whose folders are not known, or cannot be mounted: every use says so, and none is another
/// session's or this machine's.
#[derive(Debug)]
struct NoWorkspace(String);

impl NoWorkspace {
    fn error(&self) -> BackendError {
        unavailable(format!("{}. Nothing was run.", self.0))
    }
}

#[async_trait]
impl SandboxBackend for NoWorkspace {
    async fn execute(&self, _command: BackendCommand) -> Result<BackendOutput, BackendError> {
        Err(self.error())
    }

    async fn upload_files(
        &self,
        _files: Vec<Upload>,
    ) -> Result<Vec<Result<(), FileError>>, BackendError> {
        Err(self.error())
    }

    async fn download_files(
        &self,
        _paths: Vec<String>,
    ) -> Result<Vec<Result<Vec<u8>, FileError>>, BackendError> {
        Err(self.error())
    }
}

/// The containers of one `Sandbox`.
#[derive(Debug)]
pub struct ContainerPlaces {
    shared: Arc<Shared>,
    places: Mutex<HashMap<Option<String>, Arc<Container>>>,
    /// With `mount_workspace`: what the container of each open session is made with, or why it cannot be.
    workspaces: Mutex<HashMap<String, Result<Arc<Made>, String>>>,
}

impl ContainerPlaces {
    /// Checks the options. Nothing is started, and no engine is looked for. `private` are folders and files of the
    /// caller no container gets, beside those ish knows of.
    pub fn new(options: ContainerOptions, private: &[PathBuf]) -> Result<Self, String> {
        Ok(ContainerPlaces {
            shared: Arc::new(Shared {
                base: Arc::new(Made::with(options, private)?),
                private: private.to_vec(),
                engine: Mutex::default(),
                #[cfg(any(test, feature = "test-hooks"))]
                given: OnceLock::new(),
                records: OnceLock::new(),
                labels: OnceLock::new(),
                closed: AtomicBool::new(false),
            }),
            places: Mutex::default(),
            workspaces: Mutex::default(),
        })
    }

    /// Uses `program` as the engine and keeps the records in `records`.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn with_engine(self, kind: EngineKind, program: PathBuf, records: PathBuf) -> Self {
        let _ = self.shared.given.set(Engine { kind, program });
        let _ = self.shared.records.set(Records::at(records));
        self
    }

    /// Keeps the records in `records`, with the engine found as always.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn with_records(self, records: PathBuf) -> Self {
        let _ = self.shared.records.set(Records::at(records));
        self
    }

    pub fn options(&self) -> &ContainerOptions {
        &self.shared.base.options
    }

    /// What the container of `session` is made with, or why there is none.
    fn made(&self, session: Option<&str>) -> Result<Arc<Made>, String> {
        match session.filter(|_| self.shared.base.options.mount_workspace) {
            None => Ok(self.shared.base.clone()),
            Some(session) => self
                .workspaces
                .lock()
                .get(session)
                .cloned()
                .unwrap_or_else(|| Err(format!("the session '{session}' is not open here"))),
        }
    }

    /// What the container of a session with `folders` of this machine is made with.
    fn with_folders(&self, folders: &[String]) -> Result<Made, String> {
        let mut options = self.shared.base.options.clone();
        let refused = refused_sources(&self.shared.private);
        let writable = options.workspace_writable;
        let mut found: Vec<Mount> = Vec::new();
        for folder in folders {
            let mount = Mount {
                source: checked_folder(folder, &refused)?,
                target: inside_name(folder)?,
                writable,
            };
            found.extend(common_git(Path::new(folder), &mount));
            found.push(mount);
        }
        // The outermost first; what lies in one of them is there already.
        found.sort_by_key(|mount| mount.target.len());
        let own = options.mounts.len();
        for mount in found {
            let there = options.mounts[own..].iter().any(|other| {
                let inside = super::path::relative_to(&other.target, &mount.target);
                inside.is_some_and(|rest| {
                    let same = if rest == "." {
                        other.source.clone()
                    } else {
                        other.source.join(rest)
                    };
                    same == mount.source
                })
            });
            if !there {
                options.mounts.push(mount);
            }
        }
        Made::with(options, &self.shared.private)
    }

    fn known(&self, session: &str) -> Option<Arc<Container>> {
        if !self.shared.base.options.per_session {
            return None;
        }
        self.places.lock().remove(&Some(session.to_string()))
    }
}

impl SeparateSandbox {
    /// A sandbox in containers made with `options`. `private` are folders and files of the caller no container gets, such
    /// as where a program keeps the user's logins.
    pub fn in_container(
        options: ContainerOptions,
        private: &[PathBuf],
        default_timeout: Option<f64>,
    ) -> Result<Self, String> {
        let places = ContainerPlaces::new(options, private)?;
        let options = places.options();
        let settings = SeparateSettings {
            working_dir: options.working_dir.clone(),
            default_timeout,
            folders: options.mounts.iter().map(|m| m.target.clone()).collect(),
        };
        SeparateSandbox::new(Arc::new(places), settings)
    }
}

/// The folder of this machine a session asks for, by its real path.
fn checked_folder(folder: &str, refused: &[Refused]) -> Result<PathBuf, String> {
    if !Path::new(folder).is_absolute() {
        return Err(format!(
            "'{folder}' must be the absolute path of a folder of this machine"
        ));
    }
    let real = checked_source(Path::new(folder), refused)?;
    if !real.is_dir() {
        return Err(format!("'{folder}' is not a folder"));
    }
    Ok(real)
}

/// The name of a folder of this machine inside a container: its own path, and for `C:\a\b` `/c/a/b`.
fn inside_name(folder: &str) -> Result<String, String> {
    // Windows also names `C:\a` as `\\?\C:\a` (what `std::fs::canonicalize` returns).
    let folder = &*ish_data_plane::paths::simplify_windows_verbatim_str(folder);
    if folder.starts_with('/') {
        return super::path::checked("a folder", folder);
    }
    let mut letters = folder.chars();
    match (letters.next(), letters.next()) {
        (Some(drive), Some(':')) if drive.is_ascii_alphabetic() => {
            let rest = letters.as_str().replace('\\', "/");
            let path = format!("/{}/{rest}", drive.to_ascii_lowercase());
            super::path::checked("a folder", &path)
        }
        _ => Err(format!(
            "the folder '{folder}' has no name inside a container; name it by a drive letter"
        )),
    }
}

/// The git folder a linked worktree shares with its repository, which git needs beside the worktree itself. It counts only
/// when that repository names the worktree too: a file in the folder alone opens no other place.
fn common_git(folder: &Path, mount: &Mount) -> Option<Mount> {
    let link = mount.source.join(".git");
    if !std::fs::symlink_metadata(&link).ok()?.is_file() {
        return None;
    }
    let first_line = |path: &Path| {
        let mut text = String::new();
        // a file the other one names may be a pipe
        let file = ish_data_plane::folder_file::open_regular(path).ok()?;
        std::io::Read::read_to_string(&mut std::io::Read::take(file, 16 * 1024), &mut text).ok()?;
        text.lines().next().map(str::to_string)
    };
    let real = |path: &Path| ish_data_plane::paths::canonicalize(path).ok();
    let named = first_line(&link)?
        .strip_prefix("gitdir:")?
        .trim()
        .to_string();
    let named = folder.join(named);
    let (entry, list) = (real(&named)?, named.parent()?);
    let common = real(list.parent()?)?;
    if entry.parent()?.file_name()? != "worktrees"
        || entry.parent()?.parent()? != common
        || common.file_name()? != ".git"
    {
        return None;
    }
    let back = real(&entry.join(first_line(&entry.join("gitdir"))?))?;
    (back == link).then_some(())?;
    // Under the name the worktree calls it by.
    let target = inside_name(list.parent()?.to_str()?).ok()?;
    Some(Mount {
        source: common,
        target,
        writable: mount.writable,
    })
}

/// The first 16 hexadecimal digits of the SHA-256 of `text`.
fn digest(text: &str) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(text.as_bytes())[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[async_trait]
impl SandboxPlaces for ContainerPlaces {
    fn place(&self, session: Option<&str>) -> Arc<dyn SandboxBackend> {
        let made = match self.made(session) {
            Ok(made) => made,
            Err(why) => return Arc::new(NoWorkspace(why)),
        };
        let key = session
            .filter(|_| self.shared.base.options.per_session)
            .map(str::to_string);
        self.places
            .lock()
            .entry(key.clone())
            .or_insert_with(|| Container::new(self.shared.clone(), made, key))
            .clone()
    }

    fn per_session(&self) -> bool {
        self.shared.base.options.per_session
    }

    fn mounts_workspace(&self) -> bool {
        self.shared.base.options.mount_workspace
    }

    fn workspace_folder(&self, folder: &str) -> Result<String, String> {
        self.with_folders(&[folder.to_string()])?;
        inside_name(folder)
    }

    fn set_workspace(&self, session: &str, folders: &[String]) {
        let made = self.with_folders(folders).map(Arc::new);
        let before = self
            .workspaces
            .lock()
            .insert(session.to_string(), made.clone());
        let same = matches!((before, made), (Some(Ok(before)), Ok(made)) if before.fingerprint == made.fingerprint);
        if !same {
            // Its container has the folders of before; a new one is made at the next use.
            self.places.lock().remove(&Some(session.to_string()));
        }
    }

    fn may_reach_network(&self) -> bool {
        self.shared.base.options.network
    }

    fn confinement(&self, session: Option<&str>) -> SandboxState {
        let options = &self.shared.base.options;
        let mode = match options.network {
            true => SandboxMode::ContainerNetwork,
            false => SandboxMode::Container,
        };
        // Looked for, not started. Without one nothing runs, and the first use says so.
        let engine = self.shared.engine().map(|engine| engine.kind).ok();
        let backend = match engine.or(options.engine) {
            Some(EngineKind::Podman) => ConfinementBackend::Podman,
            Some(EngineKind::Docker) | None => ConfinementBackend::Docker,
        };
        let written = self.mounts(session).into_iter().filter(|m| m.writable);
        let roots = written.map(|mount| mount.source.to_string_lossy().into_owned());
        let mut state = SandboxState::apart(mode, backend, roots.collect());
        // As the engine said at the last start; before one, a system with SELinux counts as one whose engine uses it.
        let labels = || match self.shared.labels.get() {
            Some(labels) => *labels,
            None => Path::new("/sys/fs/selinux/enforce").exists(),
        };
        if !self.mounts(session).is_empty() && labels() {
            state.limits.push(SandboxLimit::SelinuxLabelsOff);
        }
        state
    }

    fn mounts(&self, session: Option<&str>) -> Vec<Mount> {
        self.made(session)
            .map(|made| made.options.mounts.clone())
            .unwrap_or_else(|_| self.shared.base.options.mounts.clone())
    }

    fn knows_session(&self, session: &str) -> bool {
        let records = self.shared.records();
        records.is_ok_and(|records| !records.names_of(&digest(session)).is_empty())
    }

    fn note_session(&self, session: &str) {
        if !self.shared.base.options.per_session {
            return;
        }
        let Ok(records) = self.shared.records() else {
            return;
        };
        let Ok(installation) = records.installation() else {
            return;
        };
        let Ok(made) = self.made(Some(session)) else {
            return;
        };
        let name = session_name(&installation, session, &made.fingerprint);
        let mut names = records.names_of(&digest(session));
        if !names.contains(&name) {
            names.push(name);
            records.set_names(&digest(session), &names);
        }
    }

    fn about(&self, session: Option<&str>) -> Vec<String> {
        let options = &self.shared.base.options;
        let mut said = vec![if options.network {
            "It has a network.".to_string()
        } else {
            "It has no network, so nothing can be downloaded or installed from one.".to_string()
        }];
        said.extend(self.mounts(session).iter().map(|mount| {
            let kind = if mount.writable {
                "changes there are the user's own files"
            } else {
                "read-only"
            };
            format!(
                "`{}` is a folder of the user's machine ({kind}).",
                mount.target
            )
        }));
        for open in open_in(&self.mounts(session)) {
            said.push(match open {
                OPEN_GIT => "A writable folder has no git repository whose settings and hooks are kept read-only: what a command makes there, the user's git runs on their machine.".to_string(),
                _ => "A writable folder's `.ish` is not kept read-only: what a command puts there, ish reads on the user's machine.".to_string(),
            });
        }
        said
    }

    async fn close_session(&self, session: &str) -> Vec<String> {
        if !self.shared.base.options.per_session {
            return Vec::new();
        }
        // Not used by this process: one an earlier process made is still this session's.
        let made = self.made(Some(session));
        self.workspaces.lock().remove(session);
        let place = self.known(session).or_else(|| {
            let place = Container::new(self.shared.clone(), made.ok()?, Some(session.into()));
            Some(place)
        });
        let mut left = Vec::new();
        if let Some(place) = &place {
            left = place.close().await;
        }
        if let (Ok(records), Ok(engine)) = (self.shared.records(), self.shared.engine()) {
            let name = place.as_ref().and_then(|place| place.name.get());
            let name = name.map(String::as_str).unwrap_or_default();
            remove_others(&engine, records, session, name).await;
        }
        left
    }

    async fn rest_session(&self, session: &str) {
        self.workspaces.lock().remove(session);
        if let Some(place) = self.known(session) {
            place.rest().await;
        }
    }

    async fn close(&self) -> Vec<String> {
        self.shared.closed.store(true, Ordering::SeqCst);
        let places: Vec<_> = self.places.lock().drain().map(|(_, place)| place).collect();
        let mut left = Vec::new();
        for place in places {
            left.extend(place.close().await);
        }
        left
    }
}

/// Where a container stands, as far as this process knows.
#[derive(Debug)]
enum State {
    /// Not looked for yet, or gone.
    None,
    Running(Held),
    /// Stopped, with its files.
    Stopped(Held),
}

/// One container, made at its first use.
#[derive(Debug)]
struct Container {
    shared: Arc<Shared>,
    made: Arc<Made>,
    session: Option<String>,
    /// Settled at the first use: it holds the name of the installation.
    name: OnceLock<String>,
    state: tokio::sync::Mutex<State>,
    /// When its use was last put on record.
    noted: Mutex<Option<Instant>>,
    /// The engine was asked to make it, so there may be one to remove.
    asked: AtomicBool,
    /// The engine's answer to `run`, `None` while it is on its way.
    making: Mutex<Option<watch::Receiver<Option<RunAnswer>>>>,
    closed: AtomicBool,
    closing: Notify,
    /// Warnings the next answer carries.
    told: Mutex<Vec<String>>,
}

type RunAnswer = Result<Done, String>;

/// Has the engine make a container, on a thread of its own: its command is not ended when the call that asked for it is
/// dropped or its runtime goes. The engine may make the container all the same, and only after it has answered is there
/// one to remove.
fn make(
    engine: Engine,
    arguments: Vec<String>,
    limit: Duration,
) -> std::io::Result<watch::Receiver<Option<RunAnswer>>> {
    let (tell, told) = watch::channel(None);
    std::thread::Builder::new()
        .name("ish-container-run".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            let answer = match runtime {
                Ok(runtime) => runtime.block_on(engine.run(&arguments, None, limit)),
                Err(error) => Err(error.to_string()),
            };
            // Nobody listens once the sandbox is gone.
            let _ = tell.send(Some(answer));
        })?;
    Ok(told)
}

fn unavailable(text: impl Into<String>) -> BackendError {
    BackendError::Unavailable(text.into())
}

fn gone() -> BackendError {
    BackendError::Gone(
        "the sandbox's container is gone, with the files and processes in it. The next call starts a new, empty one."
            .into(),
    )
}

/// Whether the engine says that there is no such container.
fn no_such(done: &Done) -> bool {
    let said = done.stderr.to_ascii_lowercase();
    [
        "no such container",
        "no such object",
        "no container with name",
    ]
    .iter()
    .any(|text| said.contains(text))
}

impl Shared {
    fn records(&self) -> Result<&Records, BackendError> {
        if let Some(records) = self.records.get() {
            return Ok(records);
        }
        let records = Records::of_user().map_err(BackendError::Unavailable)?;
        Ok(self.records.get_or_init(|| records))
    }

    fn engine(&self) -> Result<Engine, BackendError> {
        #[cfg(any(test, feature = "test-hooks"))]
        if let Some(engine) = self.given.get() {
            return Ok(engine.clone());
        }
        let mut known = self.engine.lock();
        if let Some(engine) = known.as_ref().filter(|engine| engine.is_ours()) {
            return Ok(engine.clone());
        }
        let engine = Engine::find(self.base.options.engine).map_err(BackendError::Unavailable)?;
        Ok(known.insert(engine).clone())
    }
}

/// The name of the container `session` has with the options of `fingerprint`: the same in every process.
fn session_name(installation: &str, session: &str, fingerprint: &str) -> String {
    let which = digest(&format!("{session}\n{fingerprint}"));
    format!("ish-{}-s-{which}", &installation[..8])
}

impl Container {
    fn new(shared: Arc<Shared>, made: Arc<Made>, session: Option<String>) -> Arc<Self> {
        let container = Arc::new(Container {
            shared,
            made,
            session,
            name: OnceLock::new(),
            state: tokio::sync::Mutex::new(State::None),
            noted: Mutex::new(None),
            told: Mutex::default(),
            asked: AtomicBool::new(false),
            making: Mutex::new(None),
            closed: AtomicBool::new(false),
            closing: Notify::new(),
        });
        let mut live = LIVE.lock();
        live.retain(|other| other.strong_count() > 0);
        live.push(Arc::downgrade(&container));
        container
    }

    fn records(&self) -> Result<&Records, BackendError> {
        self.shared.records()
    }

    fn engine(&self) -> Result<Engine, BackendError> {
        self.shared.engine()
    }

    /// The container's name: a session's is the same in every process, any other's is its own.
    fn name(&self, installation: &str) -> &str {
        self.name.get_or_init(|| match &self.session {
            Some(session) => session_name(installation, session, &self.made.fingerprint),
            None => format!("ish-{}-r-{}", &installation[..8], short_id()),
        })
    }

    fn has_record(&self) -> bool {
        let Ok(records) = self.records() else {
            return false;
        };
        let Ok(installation) = records.installation() else {
            return false;
        };
        let name = self.name(&installation);
        records.has_made(name)
    }

    async fn ask(&self, arguments: &[&str], timeout: Duration) -> Result<Done, BackendError> {
        let arguments: Vec<String> = arguments.iter().map(|text| text.to_string()).collect();
        self.engine()?
            .run(&arguments, None, timeout)
            .await
            .map_err(|why| unavailable(format!("{why}. Nothing was run.")))
    }

    /// Waits for a `run` that is still on its way, also one whose caller was dropped.
    async fn run_answered(&self) {
        let making = self.making.lock().clone();
        if let Some(mut making) = making {
            // (A thread that ended without an answer has nothing more to make.)
            let _ = making.wait_for(Option::is_some).await;
        }
    }

    /// The container's state in the engine's words; `None` when there is no such container.
    async fn status(&self, name: &str) -> Result<Option<String>, BackendError> {
        let question = [
            "container",
            "inspect",
            "--format",
            "{{.State.Status}}",
            name,
        ];
        let done = self.ask(&question, ENGINE_ANSWER).await?;
        if done.ok() {
            return Ok(Some(done.text()));
        }
        if no_such(&done) {
            return Ok(None);
        }
        Err(self.engine_failed(&done))
    }

    fn engine_failed(&self, done: &Done) -> BackendError {
        let name = self
            .shared
            .engine()
            .map_or("the container engine", |engine| engine.kind.name());
        unavailable(format!(
            "{name} cannot be used: {}. Nothing was run.",
            done.said()
        ))
    }

    /// The name of the container, which runs when this returns.
    async fn ready(&self) -> Result<&str, BackendError> {
        let mut state = self.state.lock().await;
        let closed =
            || self.closed.load(Ordering::SeqCst) || self.shared.closed.load(Ordering::SeqCst);
        if closed() {
            return Err(BackendError::Failed("the sandbox is closed".into()));
        }
        if !matches!(*state, State::Running(_)) {
            let closing = self.closing.notified();
            tokio::pin!(closing);
            // From here on a close is heard, one that came just before too.
            closing.as_mut().enable();
            if closed() {
                return Err(BackendError::Failed("the sandbox is closed".into()));
            }
            tokio::select! {
                ready = self.start(&mut state) => ready?,
                _ = closing => return Err(BackendError::Failed("the sandbox is closed".into())),
            }
        }
        if let State::Running(held) = &*state {
            let mut noted = self.noted.lock();
            if noted.is_none_or(|at| at.elapsed() > Duration::from_secs(10)) {
                held.used(self.made.options.idle_timeout);
                *noted = Some(Instant::now());
            }
        }
        Ok(self.name.get().map(String::as_str).unwrap_or_default())
    }

    /// Brings the container up: starts a stopped one, finds a session's, or makes a new one.
    async fn start(&self, state: &mut State) -> Result<(), BackendError> {
        let limit = self.made.options.start_timeout;
        let work = self.start_untimed(state);
        tokio::time::timeout(limit, work).await.unwrap_or_else(|_| {
            Err(unavailable(format!(
                "the container of image '{}' did not start within {} s. Nothing was run.",
                self.made.options.image,
                limit.as_secs_f64()
            )))
        })
    }

    async fn start_untimed(&self, state: &mut State) -> Result<(), BackendError> {
        let options = &self.made.options;
        let engine = self.engine()?;
        let records = self.records()?;
        let installation = records.installation().map_err(BackendError::Unavailable)?;
        let name = self.name(&installation);
        // Asked first, so a stopped engine is named as the reason and not what fails after it.
        let facts = engine.facts(ENGINE_ANSWER).await.map_err(|why| {
            unavailable(format!(
                "{} cannot be used: {why}. Nothing was run.",
                engine.kind.name()
            ))
        })?;
        let _ = self.shared.labels.set(facts.selinux);
        // A start that was cut short may still be asking for this name.
        self.run_answered().await;
        sweep(&engine, records, &installation).await;
        let was_stopped = matches!(*state, State::Stopped(_));
        if let (Some(session), State::None) = (&self.session, &*state) {
            if first_of_new_name(records, session, name) {
                return Err(gone());
            }
        }
        let held = match std::mem::replace(state, State::None) {
            State::Stopped(held) | State::Running(held) => held,
            State::None => records.hold(name).map_err(BackendError::Unavailable)?,
        };
        let known = was_stopped || held.made();
        // One is there after an idle stop, from an earlier process of the session, or from a start that was cut short.
        if known || self.asked.load(Ordering::SeqCst) {
            match self.status(name).await? {
                Some(status) => {
                    let mut ready = self.bring_back(name, &status).await;
                    if ready.is_ok() && !held.made() {
                        // Its start was cut short before it was made ready. It is not removed: another sandbox of
                        // the session may be using it.
                        ready = match self.settle(name).await {
                            Ok(None) => Ok(()),
                            Ok(Some(trouble)) => Err(self.not_ready(&trouble)),
                            Err(error) => Err(error),
                        };
                    }
                    if let Err(error) = ready {
                        *state = State::Stopped(held);
                        return Err(error);
                    }
                    held.set_made(true);
                    *state = State::Running(held);
                    return Ok(());
                }
                None if known => {
                    held.set_made(false);
                    self.asked.store(false, Ordering::SeqCst);
                    return Err(gone());
                }
                None => {}
            }
        }
        let user = self.user(&engine, facts).await?;
        let mounts = &options.mounts;
        records
            .keep_folders(name, &missing_folders(mounts), || {
                let protected = with_protected(mounts).into_iter();
                protected
                    .filter(|mount| !mount.writable)
                    .map(|mount| mount.source)
                    .collect()
            })
            .map_err(|error| {
                unavailable(format!(
                    "could not keep the record of the container's folders: {error}. Nothing was run."
                ))
            })?;
        let arguments = run_arguments(
            options,
            &Start {
                name,
                installation: &installation,
                session: self.session.as_deref(),
                kind: engine.kind,
                facts,
                user: &user,
                keep_id: facts.rootless
                    && engine.kind == EngineKind::Podman
                    && own_user().as_deref() == Some(user.as_str()),
            },
        );
        let mut making = {
            let mut slot = self.making.lock();
            if self.closed.load(Ordering::SeqCst) {
                return Err(BackendError::Failed("the sandbox is closed".into()));
            }
            self.asked.store(true, Ordering::SeqCst);
            let making = make(engine.clone(), arguments, options.start_timeout)
                .map_err(|error| unavailable(format!("{error}. Nothing was run.")))?;
            *slot = Some(making.clone());
            making
        };
        let made = making
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|answer| answer.clone())
            .unwrap_or_else(|| Err("the engine's command ended without an answer".into()))
            .map_err(BackendError::Unavailable)?;
        let theirs = !made.ok() && made.stderr.contains("already in use");
        if theirs {
            // Another sandbox of the same session was a moment faster: its container is this one's too, and never
            // removed here.
            self.wait_for_theirs(name, &made).await?;
        }
        let trouble = if theirs {
            None
        } else if !made.ok() {
            Some(format!("could not start: {}", made.said()))
        } else {
            // The engine starts it all the same when the system cannot keep a limit.
            made.stderr
                .lines()
                .find(|line| line.contains("discarded"))
                .map(|line| {
                    format!(
                        "cannot keep a limit it was given: {}. Set that limit to 0 to go on without it",
                        line.trim().trim_start_matches("WARNING: ").trim_end_matches('.')
                    )
                })
        };
        let trouble = match trouble {
            Some(trouble) => Some(trouble),
            None => self.settle(name).await?,
        };
        if let Some(trouble) = trouble {
            if theirs {
                return Err(self.not_ready(&trouble));
            }
            // The engine keeps a container that was made and could not start.
            let _ = self
                .ask(&["rm", "--force", "--volumes", name], ENGINE_ANSWER)
                .await;
            self.asked.store(false, Ordering::SeqCst);
            records.give_back(name);
            return Err(self.not_ready(&trouble));
        }
        held.set_made(true);
        *state = State::Running(held);
        Ok(())
    }

    fn not_ready(&self, trouble: &str) -> BackendError {
        unavailable(format!(
            "the container of image '{}' {trouble}. Nothing was run.",
            self.made.options.image
        ))
    }

    /// Waits until the container another sandbox of the session is just starting runs. The engine makes a container
    /// first and starts it then.
    async fn wait_for_theirs(&self, name: &str, made: &Done) -> Result<(), BackendError> {
        let until = tokio::time::Instant::now() + THEIR_START;
        loop {
            match self.status(name).await?.as_deref() {
                Some("running") => return Ok(()),
                Some(_) if tokio::time::Instant::now() < until => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                _ => return Err(self.not_ready(&format!("could not start: {}", made.said()))),
            }
        }
    }

    /// Starts the container again that `status` says is there.
    async fn bring_back(&self, name: &str, status: &str) -> Result<(), BackendError> {
        if status == "running" {
            return Ok(());
        }
        let limit = self.made.options.start_timeout;
        let started = self.ask(&["start", name], limit).await?;
        if started.ok() {
            return Ok(());
        }
        Err(unavailable(format!(
            "the sandbox's container could not be started again: {}. Nothing was run.",
            started.said()
        )))
    }

    /// The user the container runs as. Fetches the image when it is not there.
    async fn user(&self, engine: &Engine, facts: Facts) -> Result<String, BackendError> {
        let options = &self.made.options;
        let image = &options.image;
        let question = ["image", "inspect", "--format", "{{.Config.User}}", image];
        let mut found = self.ask(&question, ENGINE_ANSWER).await?;
        if !found.ok() {
            let pulled = self.ask(&["pull", image], options.start_timeout).await?;
            if !pulled.ok() {
                return Err(unavailable(format!(
                    "{} could not download the image '{image}': {}. Nothing was run.",
                    engine.kind.name(),
                    pulled.said()
                )));
            }
            found = self.ask(&question, ENGINE_ANSWER).await?;
            if !found.ok() {
                return Err(self.engine_failed(&found));
            }
        }
        if let Some(user) = &options.user {
            return Ok(user.clone());
        }
        if options.mounts.iter().any(|mount| mount.writable) {
            if let Some(own) = own_user() {
                // Root inside a docker without root is the user of this process outside.
                let mapped = facts.rootless && engine.kind == EngineKind::Docker;
                return Ok(if mapped { "0:0".into() } else { own });
            }
        }
        let user = found.text();
        let name = user.split(':').next().unwrap_or_default();
        Ok(match name {
            "" | "root" | "0" => PLAIN_USER.into(),
            _ => user,
        })
    }

    /// Checks once that the image can be used and makes the folders ish needs; what is wrong with it otherwise.
    async fn settle(&self, name: &str) -> Result<Option<String>, BackendError> {
        let folder = &self.made.options.working_dir;
        for last in [false, true] {
            let id = short_id();
            let done = self
                .send(name, script::settle(&id, folder), ENGINE_ANSWER)
                .await?;
            let output = String::from_utf8_lossy(&done.stdout);
            let Some(answer) = script::answer(&id, &output) else {
                return Ok(Some(format!(
                    "has no shell that runs commands: {}",
                    done.said()
                )));
            };
            let said = |word: &str| {
                let mut lines = answer.lines.iter();
                lines.find_map(|line| line.strip_prefix(word))
            };
            if let Some(names) = said("missing ") {
                return Ok(Some(format!("lacks programs ish needs: {names}")));
            }
            if answer.lines.contains(&"nostore") {
                return Ok(Some(format!(
                    "has no folder {} its user can write",
                    script::STATE_DIR
                )));
            }
            let Some(closed) = said("closed ") else {
                return Ok(None);
            };
            if last || self.mounted(folder) {
                break;
            }
            // Its user may not make it, and no process of root runs inside: the engine puts it there, for that user.
            let mut words = closed.splitn(3, ' ');
            let mut number = || words.next().and_then(|word| word.parse::<u32>().ok());
            let (Some(user), Some(group)) = (number(), number()) else {
                break;
            };
            let there = words.next().unwrap_or("/");
            for (parent, new) in folders_to_put(there, folder) {
                let Some(archive) = folder_archive(new, user, group) else {
                    break;
                };
                let arguments = ["cp", "-", &format!("{name}:{parent}")].map(String::from);
                let put = self
                    .engine()?
                    .run(&arguments, Some(archive), ENGINE_ANSWER)
                    .await
                    .map_err(BackendError::Failed)?;
                if !put.ok() {
                    return Ok(Some(format!(
                        "has no working folder '{folder}', and it could not be made: {}",
                        put.said()
                    )));
                }
            }
        }
        // A folder mounted read-only is the application's choice.
        Ok((!self.mounted(folder))
            .then(|| format!("has a working folder '{folder}' its user cannot write")))
    }

    /// Notes, for the next answer, the protected names of this machine that a call made: `absent` were not there
    /// before it.
    fn tell_made(&self, absent: Vec<PathBuf>) {
        for path in absent {
            if std::fs::symlink_metadata(&path).is_ok() {
                self.told.lock().push(format!(
                    "[warning: the call in the sandbox made '{}' on the user's machine. It is not protected: what programs there read or run from it came from the sandbox.]",
                    path.display()
                ));
            }
        }
    }

    fn mounted(&self, folder: &str) -> bool {
        self.made
            .options
            .mounts
            .iter()
            .any(|mount| super::path::within(&mount.target, folder))
    }

    async fn send(
        &self,
        name: &str,
        text: String,
        timeout: Duration,
    ) -> Result<Done, BackendError> {
        self.engine()?
            .run(&exec_arguments(name), Some(text.into_bytes()), timeout)
            .await
            .map_err(BackendError::Failed)
    }

    /// Why a command of the engine for this container failed: `None` when the container is there and runs, so it was
    /// not the engine. `Ok` tells that it had stopped before, so nothing of the command ran.
    async fn trouble(&self, name: &str, done: &Done) -> Option<Result<(), BackendError>> {
        let said = done.stderr.to_ascii_lowercase();
        let refused = done.stdout.is_empty()
            && (said.contains("is not running") || said.contains("on running containers"));
        let mut state = self.state.lock().await;
        let status = self.status(name).await;
        if matches!(&status, Ok(Some(status)) if status == "running") {
            return None;
        }
        let held = match std::mem::replace(&mut *state, State::None) {
            State::Running(held) | State::Stopped(held) => held,
            State::None => return refused.then_some(Ok(())),
        };
        Some(match status {
            Ok(None) => {
                held.set_made(false);
                self.asked.store(false, Ordering::SeqCst);
                Err(gone())
            }
            Ok(Some(_)) => {
                *state = State::Stopped(held);
                if refused {
                    Ok(())
                } else {
                    Err(BackendError::Failed(
                        "the sandbox's container stopped, and the processes in it with it. The next call starts it again; its files are kept."
                            .into(),
                    ))
                }
            }
            Err(error) => {
                // Asked again by the next call.
                *state = State::Stopped(held);
                Err(error)
            }
        })
    }

    /// Runs the engine with the arguments `make` gives for the container, bringing the container up before; once more
    /// when it had just stopped itself for being idle.
    async fn with_container(
        &self,
        make: impl Fn(&str) -> Vec<String> + Send + Sync,
        input: Vec<u8>,
        timeout: Duration,
    ) -> Result<Done, BackendError> {
        for last in [false, true] {
            let name = self.ready().await?;
            let done = self
                .engine()?
                .run(&make(name), Some(input.clone()), timeout)
                .await
                .map_err(BackendError::Failed)?;
            if done.ok() {
                return Ok(done);
            }
            // A command that ended so itself is not the engine's trouble, and the engine is not asked about it.
            if done.stderr.is_empty() && !matches!(done.status, 125..=127 | 137) {
                return Ok(done);
            }
            match self.trouble(name, &done).await {
                None => return Ok(done),
                Some(Err(error)) => return Err(error),
                Some(Ok(())) if last => {
                    return Err(BackendError::Failed(format!(
                        "the sandbox's container does not stay up: {}",
                        done.said()
                    )))
                }
                Some(Ok(())) => {}
            }
        }
        unreachable!("the second try returns")
    }

    async fn upload(&self, file: Upload) -> Result<Result<(), FileError>, BackendError> {
        let Ok(path) = super::path::checked("a file", &file.path) else {
            return Ok(Err(FileError::InvalidPath));
        };
        let text = format!(
            r#"{}{}if [ -d "$2" ]; then echo directory; exit 0; fi
if e=$( {{ mkdir -p "$1" && cat >"$2"; }} 2>&1 ); then echo ok; else echo "failed $e"; fi"#,
            script::used(&short_id()),
            script::busy(&short_id())
        );
        let make = |name: &str| {
            let folder = super::path::split(&path).0;
            [
                "exec",
                "--interactive",
                "--workdir",
                "/",
                name,
                "sh",
                "-c",
                &text,
                "sh",
                folder,
                &path,
            ]
            .map(String::from)
            .to_vec()
        };
        let done = self.with_container(make, file.content, FILE_WORK).await?;
        if !done.ok() {
            return Ok(Err(FileError::Other(done.said())));
        }
        let said = done.text();
        Ok(match said.as_str() {
            "ok" => Ok(()),
            "directory" => Err(FileError::IsDirectory),
            other => {
                let why = other.strip_prefix("failed ").unwrap_or(other);
                Err(if why.contains("ermission denied") {
                    FileError::PermissionDenied
                } else {
                    FileError::Other(why.to_string())
                })
            }
        })
    }

    async fn download(&self, path: &str) -> Result<Result<Vec<u8>, FileError>, BackendError> {
        let Ok(path) = super::path::checked("a file", path) else {
            return Ok(Err(FileError::InvalidPath));
        };
        // One line that says what is there, then the bytes.
        let text = format!(
            r#"{}{}p={}
if [ -d "$p" ]; then echo directory
elif [ -f "$p" ] && [ -r "$p" ]; then
  if [ "$(wc -c <"$p")" -gt {FILE_MAX_BYTES} ]; then echo large; else echo file; cat "$p"; fi
elif [ -f "$p" ]; then echo denied
elif [ -e "$p" ]; then echo special
else echo missing; fi"#,
            script::used(&short_id()),
            script::busy(&short_id()),
            quote(&path)
        );
        let make = |name: &str| exec_arguments(name);
        let done = self
            .with_container(make, text.into_bytes(), FILE_WORK)
            .await?;
        let Some(end) = done.stdout.iter().position(|byte| *byte == b'\n') else {
            return Ok(Err(FileError::Other(done.said())));
        };
        let (head, content) = (&done.stdout[..end], &done.stdout[end + 1..]);
        Ok(match head {
            b"file" if done.ok() => Ok(content.to_vec()),
            b"file" => Err(FileError::Other(done.said())),
            b"directory" => Err(FileError::IsDirectory),
            b"denied" => Err(FileError::PermissionDenied),
            b"large" => Err(FileError::Other(format!(
                "larger than {FILE_MAX_BYTES} bytes, the most that is brought out of a container"
            ))),
            b"special" => Err(FileError::Other("not a regular file".into())),
            _ => Err(FileError::NotFound),
        })
    }

    /// Stops the container and keeps its files; the next use starts it.
    async fn rest(&self) {
        let mut state = self.state.lock().await;
        if let State::Running(held) = std::mem::replace(&mut *state, State::None) {
            held.used(self.made.options.idle_timeout);
            if let Some(name) = self.name.get() {
                let _ = self
                    .ask(&["stop", "--time", "2", name], ENGINE_ANSWER)
                    .await;
            }
        }
    }

    /// Removes the container; what could not be done.
    async fn close(&self) -> Vec<String> {
        self.closed.store(true, Ordering::SeqCst);
        self.closing.notify_waiters();
        let mut state = self.state.lock().await;
        // A container the engine is still making is removed after it is there.
        self.run_answered().await;
        let held = match std::mem::replace(&mut *state, State::None) {
            State::Running(held) | State::Stopped(held) => Some(held),
            State::None => None,
        };
        // One that an earlier process of the session made is on record.
        let made = held.is_some()
            || self.asked.load(Ordering::SeqCst)
            || (self.session.is_some() && self.has_record());
        let Some(name) = self.name.get().filter(|_| made) else {
            return Vec::new();
        };
        let removed = self
            .ask(&["rm", "--force", "--volumes", name], ENGINE_ANSWER)
            .await;
        let failed = match removed {
            Ok(done) if done.ok() || no_such(&done) => None,
            Ok(done) => Some(done.said()),
            Err(error) => Some(error.to_string()),
        };
        drop(held);
        if let Some(why) = failed {
            // Its record stays: a later process removes it.
            return vec![format!(
                "the container '{name}' could not be removed: {why}"
            )];
        }
        self.asked.store(false, Ordering::SeqCst);
        if let Ok(records) = self.records() {
            records.give_back(name);
        }
        // A session that is loaded again hears that its container is gone.
        if self.session.is_none() {
            if let Some(records) = self.shared.records.get() {
                records.forget(name);
            }
        }
        Vec::new()
    }
}

impl Drop for Container {
    /// A sandbox dropped without its close: its container goes too. A session's is left for the session.
    fn drop(&mut self) {
        if !*self.asked.get_mut() || self.session.is_some() || *self.closed.get_mut() {
            return;
        }
        let (Some(name), Ok(engine)) = (self.name.get().cloned(), self.shared.engine()) else {
            return;
        };
        let program = engine.program;
        let records = self.shared.records.get().cloned();
        let making = self.making.get_mut().take();
        let _ = std::thread::Builder::new()
            .name("ish-container-rm".into())
            .spawn(move || remove_after(making, &program, &name, records.as_ref()));
    }
}

/// Removes the container `name` with `program`, after the engine has answered a `run` that is still on its way, and then
/// what was made in the workspace for it. Blocks.
fn remove_after(
    making: Option<watch::Receiver<Option<RunAnswer>>>,
    program: &Path,
    name: &str,
    records: Option<&Records>,
) {
    while making
        .as_ref()
        .is_some_and(|making| making.borrow().is_none() && making.has_changed().is_ok())
    {
        std::thread::sleep(Duration::from_millis(50));
    }
    let removed = std::process::Command::new(program)
        .args(["rm", "--force", "--volumes", name])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    if let (true, Some(records)) = (removed.is_ok_and(|done| done.success()), records) {
        records.give_back(name);
    }
}

/// Every container of this process, for one that ends without closing its sandboxes.
static LIVE: Mutex<Vec<Weak<Container>>> = Mutex::new(Vec::new());

/// For a process that ends at once and closes nothing: removes every container its sandboxes asked an engine for, after
/// the engine has answered. Blocks. No container is made afterwards.
pub fn remove_all_now() {
    let live: Vec<_> = LIVE.lock().iter().filter_map(Weak::upgrade).collect();
    for container in &live {
        container.closed.store(true, Ordering::SeqCst);
    }
    for container in live {
        // (Locked first: a `run` on its way out is seen, or sees `closed`.)
        let making = container.making.lock().clone();
        if !container.asked.load(Ordering::SeqCst) {
            continue;
        }
        if let (Some(name), Ok(engine)) = (container.name.get(), container.shared.engine()) {
            remove_after(making, &engine.program, name, container.records().ok());
        }
    }
}

/// The ids of the user of this process, for files of this machine a container writes; `None` where the engine maps
/// them itself, and for root.
fn own_user() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: neither call can fail or touches memory.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        (uid != 0).then(|| format!("{uid}:{gid}"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Notes that `session` has the container `name` now. `true` once, when a sandbox of the session that nobody uses has a
/// container under another name and `name` never had one: other options gave it that name. The other container is left
/// alone, since it may as well be that of a second sandbox of the session, which is not used yet in this process. It
/// stops itself, and is removed after its idle limit.
fn first_of_new_name(records: &Records, session: &str, name: &str) -> bool {
    let key = digest(session);
    let mut names = records.names_of(&key);
    let known = names.iter().any(|known| known == name) || records.has_made(name);
    names.retain(|known| known != name);
    let left_alone = !known
        && names.iter().any(|other| {
            records.has_made(other)
                && records
                    .left_behind(other, true, SystemTime::now())
                    .is_some()
        });
    names.push(name.to_string());
    records.set_names(&key, &names);
    left_alone
}

/// Removes the containers of `session`, which is over, but for `name`, whose place removes it itself, and those another
/// sandbox of the session still uses in some process: they go when that one is closed.
/// Whether the container `name` says that no call in it has a live process, or does not run at all.
async fn without_live_calls(engine: &Engine, name: &str) -> bool {
    let id = short_id();
    let text = script::live(&id).into_bytes();
    let arguments = exec_arguments(name);
    let asked = engine.run(&arguments, Some(text), ENGINE_ANSWER);
    let Ok(done) = asked.await else {
        return false;
    };
    let output = String::from_utf8_lossy(&done.stdout);
    match script::answer(&id, &output) {
        Some(answer) => answer.lines.is_empty(),
        None => {
            let said = done.stderr.to_ascii_lowercase();
            said.contains("is not running")
                || said.contains("on running containers")
                || no_such(&done)
        }
    }
}

async fn remove_others(engine: &Engine, records: &Records, session: &str, name: &str) {
    let key = digest(session);
    let mut kept = Vec::new();
    for other in records.names_of(&key) {
        // One that was only noted has nothing to remove, and stays known.
        if other != name && records.has_made(&other) {
            let Some(left) = records.left_behind(&other, true, SystemTime::now()) else {
                kept.push(other);
                continue;
            };
            let remove = ["rm", "--force", "--volumes", &other].map(String::from);
            let done = engine.run(&remove, None, ENGINE_ANSWER).await;
            drop(left);
            if done.is_ok_and(|done| done.ok() || no_such(&done)) {
                records.forget(&other);
                continue;
            }
        }
        kept.push(other);
    }
    records.set_names(&key, &kept);
}

/// Removes the containers earlier processes of this installation left, once in this process.
async fn sweep(engine: &Engine, records: &Records, installation: &str) {
    static SWEPT: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());
    {
        let this = (engine.program.clone(), installation.to_string());
        let mut swept = SWEPT.lock();
        if swept.contains(&this) {
            return;
        }
        swept.push(this);
    }
    let now = SystemTime::now();
    let filter = format!("label={LABEL}={installation}");
    let question: Vec<String> = ["ps", "--all", "--filter", &filter, "--format", "{{.Names}}"]
        .map(String::from)
        .to_vec();
    let Ok(listed) = engine.run(&question, None, ENGINE_ANSWER).await else {
        return;
    };
    let ours = format!("ish-{}-", &installation[..8]);
    for name in listed.text().lines().map(str::trim) {
        // The label says whose it is, and the name has to agree.
        let Some(rest) = name.strip_prefix(&ours) else {
            continue;
        };
        let session = rest.starts_with("s-");
        let Some(left) = records.left_behind(name, session, now) else {
            continue;
        };
        // Unused by ish is not idle: a job its process left behind may still run in it.
        if !left.removable || (session && !without_live_calls(engine, name).await) {
            continue;
        }
        let remove: Vec<String> = ["rm", "--force", "--volumes", name]
            .map(String::from)
            .to_vec();
        let removed = engine.run(&remove, None, ENGINE_ANSWER).await;
        drop(left);
        // The record of a session's stays, so the session hears that it is gone.
        if removed.is_ok_and(|done| done.ok()) {
            if session {
                records.give_back(name);
            } else {
                records.forget(name);
            }
        }
    }
    records.sweep(now);
}

#[async_trait]
impl SandboxBackend for Container {
    fn notices(&self) -> Vec<String> {
        std::mem::take(&mut self.told.lock())
    }

    async fn execute(&self, command: BackendCommand) -> Result<BackendOutput, BackendError> {
        self.ready().await?;
        let absent = absent_names(&self.made.options.mounts);
        let text = format!(
            "{}{}cd /\n{}",
            script::used(&short_id()),
            environment(&self.made.options),
            command.command
        );
        let make = |name: &str| exec_arguments(name);
        let done = self
            .with_container(make, text.into_bytes(), command.timeout)
            .await;
        self.tell_made(absent);
        let done = done?;
        // What ish runs ends with 0 and says nothing beside its answer: then this is the engine's own talk.
        let mut output = String::from_utf8_lossy(&done.stdout).into_owned();
        if !done.ok() {
            output.push_str(&done.stderr);
        }
        Ok(BackendOutput {
            output,
            exit_code: done.status,
            truncated: false,
        })
    }

    async fn upload_files(
        &self,
        files: Vec<Upload>,
    ) -> Result<Vec<Result<(), FileError>>, BackendError> {
        self.ready().await?;
        let absent = absent_names(&self.made.options.mounts);
        let mut answers = Vec::with_capacity(files.len());
        for file in files {
            answers.push(self.upload(file).await);
        }
        self.tell_made(absent);
        answers.into_iter().collect()
    }

    async fn download_files(
        &self,
        paths: Vec<String>,
    ) -> Result<Vec<Result<Vec<u8>, FileError>>, BackendError> {
        let mut answers = Vec::with_capacity(paths.len());
        for path in paths {
            answers.push(self.download(&path).await?);
        }
        Ok(answers)
    }

    async fn up(&self) -> Result<bool, BackendError> {
        let _state = self.state.lock().await;
        let installation = self
            .records()?
            .installation()
            .map_err(BackendError::Unavailable)?;
        let name = self.name(&installation);
        if !self.asked.load(Ordering::SeqCst) && !self.records()?.has_made(name) {
            return Ok(false);
        }
        Ok(self.status(name).await?.as_deref() == Some("running"))
    }

    async fn restart(&self) -> Result<bool, BackendError> {
        let state = self.state.lock().await;
        let (State::Running(_), Some(name)) = (&*state, self.name.get()) else {
            return Ok(false);
        };
        let done = self
            .ask(&["restart", "--time", "1", name], ENGINE_ANSWER)
            .await?;
        if done.ok() {
            Ok(true)
        } else {
            Err(self.engine_failed(&done))
        }
    }
}

#[cfg(test)]
#[path = "container_tests.rs"]
mod tests;
