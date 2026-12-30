//! Running commands under an OS sandbox: what can be enforced on this machine, and one command's confinement.
//!
//! A command confined here
//!
//! * changes files only in its writable folders (contents, names, and what is created and deleted);
//! * reads every file but the user's keys and logins (`key_paths`) and ish's own;
//! * has no network unless it is allowed: no TCP, UDP or raw socket at all, `localhost` and DNS included;
//! * never opens a Unix socket, network or not: behind one sit processes that are not confined (a container
//!   daemon, the user's service manager, the keyring) and would do what they are asked. A connected pair of
//!   sockets (`socketpair`) works;
//! * passes all of it on to everything it starts, for good. `sudo` and other setuid programs give no rights.
//!
//! **Linux**: Landlock for files, signals, abstract sockets and `ptrace`, a seccomp filter for the rest, and,
//! where the kernel lets this user make one, a mount namespace that is read-only outside the writable folders.
//! No installed program is needed. Landlock alone cannot see a change of mode, owner, times or extended
//! attributes; without the namespace [`ConfinementStatus::limits`] says so.
//!
//! **macOS**: a Seatbelt profile applied by `/usr/bin/sandbox-exec`. Apple marks that tool, the `sandbox_init`
//! call under it and with them the profile language as deprecated, and offers no replacement for confining a
//! child process: App Sandbox is an entitlement of a signed application. The tool ships with every release and
//! is the narrowest of the three to depend on; it takes the profile of either architecture.
//!
//! **Windows** and every other system: nothing. [`status`] says so and [`Confinement::plan`] is an error.
//!
//! Nothing here falls back: a policy that cannot be enforced is an error, never a command that runs with less.
//! Running a command unconfined is the caller's separate, explicit choice
//! ([`LocalSandbox::unconfined`](crate::LocalSandbox::unconfined), [`SessionSandbox::let_out`]).

// Shared with the job supervisor's own build, which has the standard library alone.
#[doc(hidden)]
pub mod apply;
#[cfg(any(target_os = "macos", all(test, unix)))]
mod mac_tools;
mod probe;
pub mod programs;
#[cfg(any(target_os = "macos", all(test, unix)))]
mod seatbelt;
mod session;

pub use ish_data_plane::events::SandboxMode;
pub(crate) use session::enforced;
pub use session::SessionSandbox;

use crate::os_sandbox::{
    assess_sandbox_profile, SandboxCapabilities, SandboxIsolationLevel, SandboxNetworkPolicy,
    SandboxProfile,
};
use ish_data_plane::events::{SandboxLimit, SandboxReason};
use serde::Serialize;
use std::collections::BTreeMap;
#[cfg(unix)]
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// What is enforced, for this machine ([`status`]) or one command ([`Confinement::status`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ConfinementStatus {
    /// Files change only in the writable folders. Without this nothing else is claimed: a command free to write
    /// anywhere can have an unconfined program use the network for it.
    pub files: bool,
    /// The network is refused.
    pub network: bool,
    /// `landlock` or `seatbelt`.
    pub backend: Option<&'static str>,
    /// What a confined command can do all the same.
    pub limits: Vec<Limit>,
    /// Why nothing is enforced.
    pub reason: Option<String>,
    /// The same as one of the words a session's state has for it.
    pub reason_word: Option<SandboxReason>,
}

/// One thing confinement leaves open. The list is closed: what is open and not in it is a defect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Limit {
    HookProgramsWritable,
    GitConfigWritable,
    GitRedirectable,
    CredentialsReadable,
    KeysReadable,
    FileMetadataWritable,
    SignalsOutside,
    ProcessPriority,
}

impl From<Limit> for SandboxLimit {
    fn from(limit: Limit) -> Self {
        match limit {
            Limit::HookProgramsWritable => Self::HookProgramsWritable,
            Limit::GitConfigWritable | Limit::GitRedirectable => Self::GitConfigWritable,
            Limit::CredentialsReadable => Self::CredentialsReadable,
            Limit::KeysReadable => Self::KeysReadable,
            Limit::FileMetadataWritable => Self::FileMetadataWritable,
            // Its text names signals only; saying more is open than is stays on the safe side.
            Limit::SignalsOutside | Limit::ProcessPriority => Self::ProcessesReachable,
        }
    }
}

impl Limit {
    pub const ALL: [Limit; 8] = [
        Limit::HookProgramsWritable,
        Limit::GitConfigWritable,
        Limit::GitRedirectable,
        Limit::CredentialsReadable,
        Limit::KeysReadable,
        Limit::FileMetadataWritable,
        Limit::SignalsOutside,
        Limit::ProcessPriority,
    ];

    /// What a confined command can do, in a sentence.
    pub fn sentence(self) -> &'static str {
        match self {
            Limit::HookProgramsWritable => {
                "A command can change or create the project's ish settings (`.ish`) or a program that hooks or MCP servers run."
            }
            Limit::GitConfigWritable => {
                "A command can change or create the settings or hooks of a writable folder's git repository."
            }
            Limit::GitRedirectable => {
                "A command can make git use other settings and hooks without touching the protected ones, through a nested repository, a new submodule or, on Linux, a new `.git/commondir` file."
            }
            Limit::CredentialsReadable => {
                "A command can read or change some of ish's own files (settings, credentials, sessions, stored outputs), because they lie in a writable folder."
            }
            Limit::KeysReadable => {
                "A command can read and change the user's keys and logins (`~/.ssh` and the like), because they lie in a writable folder."
            }
            Limit::FileMetadataWritable => {
                "A command can change the mode, owner, times and extended attributes of the user's files anywhere."
            }
            Limit::SignalsOutside => {
                "A command can send signals to the user's other processes, and so end them."
            }
            Limit::ProcessPriority => {
                "A command can change the priority or processor affinity of the user's other processes."
            }
        }
    }
}

impl ConfinementStatus {
    fn nothing(word: SandboxReason, reason: impl Into<String>) -> Self {
        ConfinementStatus {
            reason: Some(reason.into()),
            reason_word: Some(word),
            ..Self::default()
        }
    }

    /// What a sandbox profile can ask of this machine.
    pub(crate) fn capabilities(&self) -> SandboxCapabilities {
        let enforced = self.files;
        SandboxCapabilities {
            backend: self.backend.map(str::to_owned),
            isolation_level: if enforced {
                SandboxIsolationLevel::Kernel
            } else {
                SandboxIsolationLevel::None
            },
            write_roots: enforced,
            deny_network: self.network,
            ..SandboxCapabilities::default()
        }
    }
}

/// What this machine can enforce, found out once per process by confining a process of its own and having it
/// try what must be refused.
pub fn status() -> ConfinementStatus {
    probe::machine().status.clone()
}

/// The error of a command that was to be confined where nothing can be.
fn unavailable(reason: &str) -> String {
    format!("Kernel isolation is unavailable; refusing to run unrestricted. Reason: {reason}")
}

/// For tests: this process finds no way to confine a command. Called before anything asked for one; `false`
/// when that was too late.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn find_nothing_for_tests() -> bool {
    probe::find_nothing()
}

/// How the commands of a [`LocalSandbox`](crate::LocalSandbox) are confined. Its workspace is always writable,
/// and so is a temporary folder of its own (`TMPDIR`); the shared temporary folder is not.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfinementSettings {
    /// More folders the commands may write in. Where each lies is settled when a sandbox is given these settings.
    pub folders: Vec<PathBuf>,
    pub network: SandboxNetworkPolicy,
    /// Programs that hooks and MCP servers run, which stay unchanged also where they lie in a writable folder, as
    /// do every such folder's `.ish` and its git repository's settings and hooks.
    pub protect: Vec<PathBuf>,
    /// Files of ish's own that the running session names, its store and settings among them: closed like ish's own
    /// folders, and said to be open ([`Limit::CredentialsReadable`]) where one of them cannot be, also one that is
    /// not there yet.
    pub own_files: Vec<PathBuf>,
    /// The name of the setting that confines the commands, for the text the model sees when one fails.
    pub setting: String,
}

/// The paths of one confinement beside its writable folders.
#[derive(Clone, Debug, Default)]
pub struct Paths {
    /// The user's keys and logins: not read, not changed.
    pub keys: Vec<PathBuf>,
    /// ish's own: not read, not changed.
    pub own: Vec<PathBuf>,
    /// Files of the session's own, closed as `own`; a command could make one that is missing.
    pub own_files: Vec<PathBuf>,
    /// Read although they lie in a folder of the two above.
    pub show: Vec<PathBuf>,
    /// ish's project settings and the programs they name: not changed.
    pub programs: Vec<PathBuf>,
    /// The settings and hooks of git repositories: not changed.
    pub git: Vec<PathBuf>,
    /// What is open for reasons these paths do not tell.
    pub limits: Vec<Limit>,
    /// The folder the commands find at `/dev/shm` (Linux, where they can have a view of their own).
    pub shared_memory: Option<PathBuf>,
}

/// The confinement of one command, ready to be applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Confinement {
    policy: apply::Policy,
    status: ConfinementStatus,
}

/// The settings of commands confined as `mode` says, `setting` being what the text after a failed command tells the
/// reader to change. On a machine that can enforce nothing the commands run without: then the second value is the
/// warning to show. (A command that cannot be confined on a machine that can still fails.)
pub fn for_mode(mode: SandboxMode, setting: &str) -> (Option<ConfinementSettings>, Option<String>) {
    if mode == SandboxMode::Off {
        return (None, None);
    }
    if let Some(reason) = status().reason {
        let warning = format!(
            "sandbox: not_enforced: commands run without an OS sandbox, with this user's rights and network. {reason}"
        );
        return (None, Some(warning));
    }
    let settings = ConfinementSettings {
        network: match mode {
            SandboxMode::WorkspaceNetwork => SandboxNetworkPolicy::Allow,
            _ => SandboxNetworkPolicy::Deny,
        },
        setting: setting.to_owned(),
        ..ConfinementSettings::default()
    };
    (Some(settings), None)
}

/// The line a program shows as it starts when its commands are confined, `setting` being what changes that and
/// `limits` what stays open.
pub fn notice(mode: SandboxMode, setting: &str, limits: &[SandboxLimit]) -> Option<String> {
    let network = match mode {
        SandboxMode::Off => return None,
        // Their own notice says where they run.
        SandboxMode::Container | SandboxMode::ContainerNetwork | SandboxMode::App => return None,
        SandboxMode::Workspace => "without network",
        SandboxMode::WorkspaceNetwork => "with network",
    };
    let open =
        SandboxLimit::open_files(limits).map_or_else(String::new, |open| format!("; {open}"));
    status().files.then(|| {
        format!("sandbox: {}: commands write only in the workspace folders and run {network}{open}; set by {setting}", mode.as_str())
    })
}

/// What stays open to commands that write in `folders`, `own` being as for [`describe`]. Without folders: in any.
pub fn limits_in(folders: &[PathBuf], own: &[PathBuf]) -> Vec<SandboxLimit> {
    let settings = ConfinementSettings {
        folders: folders.to_vec(),
        ..ConfinementSettings::default()
    };
    let (_, status) = describe(&settings, own);
    let mut limits: Vec<SandboxLimit> = status.limits.into_iter().map(Into::into).collect();
    if status.files && !keeps_files() {
        limits.push(SandboxLimit::HookProgramsWritable);
    }
    limits.sort();
    limits.dedup();
    limits
}

/// Whether a command can be kept from changing single files of its writable folders: files that are there, and on
/// Linux only with a view of its own of the file system. A link in such a folder can be replaced all the same.
pub fn keeps_files() -> bool {
    status().files && (cfg!(target_os = "macos") || probe::machine().mounts)
}

/// What confines commands that write in `settings.folders` on this machine, before one runs: the folders they may
/// write in (a linked worktree's repository among them) and what stays open. `own`: ish's own folders besides the
/// usual ones.
pub fn describe(
    settings: &ConfinementSettings,
    own: &[PathBuf],
) -> (Vec<PathBuf>, ConfinementStatus) {
    let machine = probe::machine();
    let mut status = machine.status.clone();
    if !status.files {
        return (Vec::new(), status);
    }
    let env = crate::shell::process_environment();
    let output = crate::os_sandbox::user_temp_dir("tool-output");
    let folders = settings.folders.clone();
    let (folders, paths) = places(folders, settings, own, &output, &env);
    status.network = settings.network != SandboxNetworkPolicy::Allow;
    status.limits.extend(&paths.limits);
    status
        .limits
        .extend(open_limits(&resolved(&folders), machine.mounts, &paths));
    status.limits.sort();
    status.limits.dedup();
    (folders, status)
}

/// What cannot be kept as it is, or closed, although it lies in one of the writable folders `write`: anything for
/// Landlock without a mount namespace (`mounts`), and with one a path that is not there yet. And what a link in such
/// a folder leads to: the link can be replaced.
fn open_limits(write: &[PathBuf], mounts: bool, paths: &Paths) -> Vec<Limit> {
    let keeps = |path: &Path| cfg!(target_os = "macos") || (mounts && path.exists());
    let open = |wanted: &[PathBuf]| {
        wanted.iter().any(|path| link_in(path, write).is_some())
            || resolved(wanted)
                .iter()
                .any(|path| write.iter().any(|root| path.starts_with(root)) && !keeps(path))
    };
    // Nothing is lost by one of these that is not there.
    let present = |wanted: &[PathBuf]| -> Vec<PathBuf> {
        let there = wanted.iter().filter(|path| path.exists());
        there.cloned().collect()
    };
    [
        (Limit::HookProgramsWritable, open(&paths.programs)),
        (Limit::GitConfigWritable, open(&paths.git)),
        (
            Limit::CredentialsReadable,
            open(&present(&paths.own)) || open(&paths.own_files),
        ),
        (Limit::KeysReadable, open(&present(&paths.keys))),
    ]
    .into_iter()
    .filter_map(|(limit, is_open)| is_open.then_some(limit))
    .collect()
}

impl Confinement {
    /// Plans the confinement `profile` describes: write in its `write_roots`, reach the network or not. An error
    /// when this machine cannot enforce all of it, or when the folders leave nothing to enforce.
    pub fn plan(profile: SandboxProfile, paths: &Paths) -> Result<Self, String> {
        let machine = probe::machine();
        if let Some(reason) = &machine.status.reason {
            return Err(unavailable(reason));
        }
        let roots: Vec<PathBuf> = profile.write_roots.iter().map(PathBuf::from).collect();
        let plan = assess_sandbox_profile(profile, &machine.status.capabilities())?;
        if !plan.accepted {
            return Err(format!(
                "this confinement cannot be enforced here: {}",
                plan.unsupported.join(", ")
            ));
        }
        // A profile's paths lose spaces and slashes at their ends, which could make one another folder's.
        let kept = |root: &&PathBuf| {
            plan.profile
                .write_roots
                .iter()
                .any(|w| Path::new(w) == *root)
        };
        if let Some(root) = roots.iter().find(|root| !kept(root)) {
            return Err(format!(
                "the writable folder {root:?}: a name that begins or ends in a space or a backslash"
            ));
        }
        let network = plan.profile.network == SandboxNetworkPolicy::Allow;
        let policy = apply::Policy {
            write: writable(&plan.profile.write_roots)?,
            hide: resolved(&[&paths.keys[..], &paths.own, &paths.own_files].concat()),
            show: resolved(&paths.show),
            protect: resolved(&[&paths.programs[..], &paths.git].concat()),
            network,
            shared_memory: paths.shared_memory.clone(),
            mounts: machine.mounts,
            terminals: machine.terminals,
            max_abi: 0,
            seatbelt: String::new(),
        };
        let mut status = machine.status.clone();
        status.network = !network;
        status.limits.extend(&paths.limits);
        status
            .limits
            .extend(open_limits(&policy.write, policy.mounts, paths));
        status.limits.sort();
        status.limits.dedup();
        Self::with_policy(policy, status)
    }

    fn with_policy(mut policy: apply::Policy, status: ConfinementStatus) -> Result<Self, String> {
        #[cfg(target_os = "macos")]
        {
            policy.seatbelt = seatbelt::profile(&policy)?;
        }
        let _ = &mut policy;
        Ok(Confinement { policy, status })
    }

    /// What this confinement enforces.
    pub fn status(&self) -> &ConfinementStatus {
        &self.status
    }

    #[cfg(unix)]
    pub(crate) fn policy(&self) -> &apply::Policy {
        &self.policy
    }

    /// For tests: the same confinement as an older kernel (its Landlock version) or one that allows no
    /// namespaces would give it.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn limited_to(&self, landlock: u32, mounts: bool) -> Self {
        let mut limited = self.clone();
        limited.policy.max_abi = landlock;
        limited.policy.mounts &= mounts;
        limited
    }

    /// `program` with `args` as a command that runs confined, in `cwd`. The caller may add to the command, but
    /// must not take its working directory or its arguments apart again.
    #[cfg(unix)]
    pub fn command(
        &self,
        program: &Path,
        args: &[OsString],
        cwd: &Path,
    ) -> Result<std::process::Command, String> {
        confined_command(Some(&self.policy), program, args, cwd)
    }
}

/// `program` with `args` in `cwd`, under `policy` when there is one: then also in a session of its own, without a
/// controlling terminal, whose process group it leads.
#[cfg(unix)]
pub(crate) fn confined_command(
    policy: Option<&apply::Policy>,
    program: &Path,
    args: &[OsString],
    cwd: &Path,
) -> Result<std::process::Command, String> {
    use std::os::unix::process::CommandExt;
    let mut argv = vec![program.as_os_str().to_owned()];
    argv.extend(args.iter().cloned());
    let argv = apply::command(policy, &argv);
    let mut command = std::process::Command::new(&argv[0]);
    command.args(&argv[1..]).current_dir(cwd);
    if let Some(policy) = policy {
        let prepared = apply::Prepared::new(policy, Some(cwd))?;
        // SAFETY: `apply` makes system calls only, in the child between fork and exec.
        unsafe {
            command.pre_exec(move || {
                // Out of the terminal ish runs in: a command that has it can type into the user's shell. The caller
                // puts the command in no process group, or this fails.
                let left = match libc::setsid() {
                    -1 => {
                        let errno = std::io::Error::last_os_error().raw_os_error();
                        Err((apply::OWN_SESSION, errno.unwrap_or(0)))
                    }
                    _ => Ok(()),
                };
                left.and_then(|()| prepared.apply())
                    .map_err(|(step, errno)| {
                        // The step travels above the error's own number (see `start_error`).
                        std::io::Error::from_raw_os_error(STEP * i32::from(step) + errno)
                    })
            });
        }
    }
    Ok(command)
}

/// An OS error number is far below this.
#[cfg(unix)]
const STEP: i32 = 1 << 16;

/// The text of an error starting a [`confined_command`] when confining it failed; `None` for any other error.
#[cfg(unix)]
pub(crate) fn start_error(error: &std::io::Error) -> Option<String> {
    let code = error
        .raw_os_error()
        .filter(|code| (STEP..STEP * 16).contains(code))?;
    Some(format!(
        "{}: {}",
        apply::Prepared::step((code / STEP) as u8),
        std::io::Error::from_raw_os_error(code % STEP)
    ))
}

/// The confinement of one `bash` call of a sandbox at `root`, planned when it is made (what lies in the folders
/// changes), and the variables to set for it. The commands' own folders ([`CALL_FOLDERS`]) lie in `output`, the
/// sandbox's output folder: they go when that goes or the session closes, and the stored outputs beside them stay
/// out of reach.
pub(crate) fn for_call(
    settings: &ConfinementSettings,
    own: &[PathBuf],
    root: &Path,
    output: &Path,
    env: &BTreeMap<String, String>,
) -> Result<(Confinement, Vec<(String, String)>), String> {
    if let Some(reason) = status().reason {
        return Err(unavailable(&reason));
    }
    let mut folders = vec![root.to_owned()];
    let more = settings.folders.iter().filter(|folder| *folder != root);
    folders.extend(more.cloned());
    for folder in &folders {
        still_there(folder)?;
    }
    let named = std::path::absolute(output).unwrap_or_else(|_| output.to_owned());
    if let Some(link) = link_in(&named, &folders) {
        return Err(format!(
            "the output folder {} is reached through the link {}, which a command could change; refusing to run",
            output.display(),
            link.display()
        ));
    }
    let output = &ish_data_plane::paths::canonicalize(output)
        .map_err(|e| format!("the output folder {}: {e}", output.display()))?;
    let folder = |name: &str| {
        call_folder(output, name)
            .map_err(|e| format!("could not make the commands' folder {name}: {e}"))
    };
    let temp = folder("tmp")?;
    // Beside the temporary folder, not in it: a command could put a link in its place there.
    let shared_memory = if cfg!(target_os = "linux") {
        Some(folder("shm")?)
    } else {
        None
    };
    #[cfg(target_os = "macos")]
    mac_tools::write_mktemp(&folder("bin")?)
        .map_err(|e| format!("could not write the commands' mktemp: {e}"))?;
    let (mut folders, mut paths) = places(folders, settings, own, output, env);
    paths.shared_memory = shared_memory;
    folders.push(temp.clone());
    for folder in &folders {
        crate::own_program::confined_commands_write_in(folder);
    }
    let write_roots = folders
        .iter()
        .map(|folder| {
            let text = folder.to_str().map(str::to_owned);
            text.ok_or_else(|| format!("{}: a folder whose name is not text", folder.display()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let profile = SandboxProfile {
        write_roots,
        network: settings.network,
        required_isolation: SandboxIsolationLevel::Kernel,
        ..SandboxProfile::default()
    };
    let confinement = Confinement::plan(profile, &paths)?;
    #[allow(unused_mut)]
    let mut set = environment(&temp, &confinement.policy.write, env);
    #[cfg(target_os = "macos")]
    set.extend(mac_tools::environment(&temp, &folder("bin")?, env));
    Ok((confinement, set))
}

/// The writable `folders` with what belongs to them, and every other path of a confinement, for commands whose
/// output lies in `output`.
fn places(
    folders: Vec<PathBuf>,
    settings: &ConfinementSettings,
    own: &[PathBuf],
    output: &Path,
    env: &BTreeMap<String, String>,
) -> (Vec<PathBuf>, Paths) {
    let mut paths = Paths {
        programs: settings.protect.clone(),
        keys: key_paths(env),
        // A repository can always be made in a folder.
        limits: vec![Limit::GitRedirectable],
        ..Paths::default()
    };
    let mut write = folders.clone();
    for folder in &folders {
        paths.programs.push(folder.join(".ish"));
        let linked = linked_worktree_folders(folder);
        if folder.join(".git").exists() {
            paths
                .git
                .extend(git_paths(folder, linked.first(), KEEPS_MISSING));
        } else {
            // `git init` is ordinary work, and its hooks and settings are then the command's.
            paths.limits.push(Limit::GitConfigWritable);
        }
        write.extend(linked);
    }
    own_paths(&mut paths, &own_folders(own, env), &write, output);
    paths.own_files = resolved(&settings.own_files);
    (write, paths)
}

/// The folders [`for_call`] makes in a sandbox's output folder: the temporary folder, what stands for `/dev/shm`,
/// and the programs ish puts before the system's.
const CALL_FOLDERS: [&str; 3] = ["tmp", "shm", "bin"];

/// The commands' folder `name` in `output` (a resolved path), made when it is not there; an error when something
/// else is.
fn call_folder(output: &Path, name: &str) -> std::io::Result<PathBuf> {
    let folder = output.join(name);
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(&folder) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    if !std::fs::symlink_metadata(&folder)?.is_dir() {
        return Err(std::io::Error::other(format!(
            "{} is not a folder",
            folder.display()
        )));
    }
    Ok(folder)
}

/// Refuses a writable folder that is not a real folder where it was when the session opened: `folder` is a path
/// without links then, and what now lies there could be a link a command made.
fn still_there(folder: &Path) -> Result<(), String> {
    let real = ish_data_plane::paths::canonicalize(folder)
        .map_err(|e| format!("the writable folder {}: {e}", folder.display()))?;
    if real != folder || !real.is_dir() {
        return Err(format!(
            "the writable folder {} is no longer the folder it was (it leads to {}); refusing to run",
            folder.display(),
            real.display()
        ));
    }
    Ok(())
}

/// Removes the commands' own folders from `output`, never through a link. The next call makes them again.
pub(crate) fn remove_call_folders(output: &Path) -> std::io::Result<()> {
    if !std::fs::symlink_metadata(output).is_ok_and(|meta| meta.is_dir()) {
        return Ok(());
    }
    let mut result = Ok(());
    // As the folders were entered when commands got them.
    let resolved = ish_data_plane::paths::canonicalize(output)?;
    for name in CALL_FOLDERS {
        match std::fs::remove_dir_all(output.join(name)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => result = Err(e),
            _ => crate::own_program::removed(&resolved.join(name)),
        }
    }
    result
}

/// Whether the system can keep a file from being made that is not there yet.
const KEEPS_MISSING: bool = cfg!(target_os = "macos");

/// What git reads its settings from and runs in `folder`, whose repository has its common folder at `common` when
/// `folder` is a linked worktree. With `missing` also the files that are mostly not there.
fn git_paths(folder: &Path, common: Option<&PathBuf>, missing: bool) -> Vec<PathBuf> {
    let link = folder.join(".git");
    let mut found = Vec::new();
    let main = match common {
        Some(common) => {
            // The file that names the repository, which could name another.
            found.push(link);
            common.clone()
        }
        None => link,
    };
    found.extend(["hooks", "config"].map(|name| main.join(name)));
    repository_paths(&main, 0, missing, &mut found);
    found
}

/// How deep repositories in a repository's `modules` are looked for; `git` allows any depth.
const MODULES_DEPTH: usize = 12;

/// The settings and hooks of the repository at `folder` (a `.git` folder), of its linked worktrees and of its
/// submodules' repositories in `modules`.
fn repository_paths(folder: &Path, depth: usize, missing: bool, found: &mut Vec<PathBuf>) {
    found.extend(["hooks", "config"].map(|name| folder.join(name)));
    // Files that are mostly not there; where making one cannot be prevented, that is `Limit::GitRedirectable`.
    let mut add = |folder: &Path, names: &[&str]| {
        let paths = names.iter().map(|name| folder.join(name));
        found.extend(paths.filter(|path| missing || path.exists()));
    };
    add(folder, &["config.worktree", "commondir"]);
    let worktrees = folders_in(&folder.join("worktrees"));
    for worktree in &worktrees {
        add(worktree, &["commondir", "gitdir", "config.worktree"]);
    }
    for holder in worktrees.iter().map(PathBuf::as_path).chain([folder]) {
        module_paths(&holder.join("modules"), depth + 1, missing, found);
    }
}

/// [`repository_paths`] of every repository under `folder`: a submodule's name may hold slashes.
fn module_paths(folder: &Path, depth: usize, missing: bool, found: &mut Vec<PathBuf>) {
    if depth > MODULES_DEPTH {
        // Deeper than looked: this folder stays as it is as a whole.
        if folder.exists() {
            found.push(folder.to_owned());
        }
        return;
    }
    for module in folders_in(folder) {
        if module.join("HEAD").is_file() {
            repository_paths(&module, depth, missing, found);
        } else {
            module_paths(&module, depth + 1, missing, found);
        }
    }
}

/// The folders directly in `folder`, links left out.
fn folders_in(folder: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    entries
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect()
}

/// ish's own folders, which neither a confined command nor a file tool reads or changes: its settings and
/// sessions, where its stored outputs and job state lie, and `more`.
pub(crate) fn own_folders(more: &[PathBuf], env: &BTreeMap<String, String>) -> Vec<PathBuf> {
    let set = |name: &str| {
        let value = env.get(name).filter(|value| !value.is_empty());
        value.map(PathBuf::from)
    };
    let mut own = more.to_vec();
    match crate::os_sandbox::per_user_root() {
        Some(root) => own.push(root),
        None => own.extend(["tool-output", "code-jobs"].map(crate::os_sandbox::user_temp_dir)),
    }
    let home = home_folder(env);
    own.extend(home.iter().map(|home| home.join(".ish")));
    // Where `sessions.db` is by default, and the settings beside it.
    let platform: &[&str] = if cfg!(target_os = "macos") {
        &["Library/Application Support/ish"]
    } else if cfg!(windows) {
        &["AppData/Roaming/ish"]
    } else {
        &[".local/share/ish", ".config/ish"]
    };
    for name in platform {
        own.extend(home.iter().map(|home| home.join(name)));
    }
    for name in ["XDG_DATA_HOME", "XDG_CONFIG_HOME", "APPDATA"] {
        own.extend(set(name).map(|folder| folder.join("ish")));
    }
    own
}

fn home_folder(env: &BTreeMap<String, String>) -> Option<PathBuf> {
    // Without the variable, the home folder the system names (a service may be started so).
    let home = env
        .get("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(std::env::home_dir);
    home.filter(|home| home.is_absolute())
}

/// The home folder the system records for this user, whatever `HOME` says.
fn system_home() -> Option<PathBuf> {
    #[cfg(unix)]
    let home = {
        use std::os::unix::ffi::OsStrExt;
        let mut buffer = vec![0u8; 16 * 1024];
        // SAFETY: `entry` is only read after the call filled it, and what it points to lies in `buffer`.
        unsafe {
            let mut entry: libc::passwd = std::mem::zeroed();
            let mut found = std::ptr::null_mut();
            let failed = libc::getpwuid_r(
                crate::private::own_uid(),
                &mut entry,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut found,
            );
            (failed == 0 && !found.is_null() && !entry.pw_dir.is_null()).then(|| {
                let home = std::ffi::CStr::from_ptr(entry.pw_dir);
                PathBuf::from(std::ffi::OsStr::from_bytes(home.to_bytes()))
            })
        }
    };
    #[cfg(not(unix))]
    let home = std::env::home_dir();
    home.filter(|home| home.is_absolute() && home.parent().is_some())
}

/// Adds ish's own folders. The sandbox's own `output` folder stays readable (a capped result names a file in it).
fn own_paths(paths: &mut Paths, own: &[PathBuf], write: &[PathBuf], output: &Path) {
    let output = resolved(&[output.to_owned()]);
    let write = resolved(write);
    for folder in resolved(own) {
        let holds_output = output.iter().any(|output| output.starts_with(&folder));
        let in_writable = write.iter().any(|root| folder.starts_with(root));
        if (holds_output && in_writable) || write.contains(&folder) {
            // It is a writable folder itself, or cannot be closed while the commands' temporary folder in it is open.
            paths.limits.push(Limit::CredentialsReadable);
        } else {
            paths.own.push(folder);
        }
    }
    paths.show.extend(output);
}

/// The writable folders, none in another. One that is missing, that is not a real folder at that very path, or that
/// holds the whole file system, is an error.
fn writable(roots: &[String]) -> Result<Vec<PathBuf>, String> {
    let mut found = Vec::new();
    for root in roots {
        let path = PathBuf::from(root);
        still_there(&path)?;
        if path.parent().is_none() {
            return Err(format!(
                "the writable folder {root} is the whole file system: nothing would be confined"
            ));
        }
        found.push(path);
    }
    // A folder sorts before what lies in it.
    found.sort();
    let mut kept: Vec<PathBuf> = Vec::new();
    for path in found {
        if !kept.iter().any(|folder| path.starts_with(folder)) {
            kept.push(path);
        }
    }
    Ok(kept)
}

/// A link on the way of `path` that lies in one of `folders` (resolved ones), and so can be replaced there.
fn link_in(path: &Path, folders: &[PathBuf]) -> Option<PathBuf> {
    let mut found = None;
    crate::os_sandbox::walk_links(path, &mut |link, _| {
        // The folder above a link is resolved by the walk, but perhaps not spelled as the file system does.
        let parent = link.parent().map(|parent| resolved(&[parent.to_owned()]));
        let parent = parent.unwrap_or_default();
        if parent
            .iter()
            .any(|p| folders.iter().any(|folder| p.starts_with(folder)))
        {
            found = Some(link.to_owned());
        }
        found.is_none()
    });
    found
}

/// Where `folder` lies now, with every link resolved: what a session settles once, when it opens. A later look
/// could find a link that a command put there.
pub fn settled(folder: &Path) -> PathBuf {
    let full = std::path::absolute(folder).unwrap_or_else(|_| folder.to_owned());
    resolved(&[full]).pop().unwrap_or_else(|| folder.to_owned())
}

/// Each path with links resolved, also where only the folder above it exists.
pub(crate) fn resolved(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = paths
        .iter()
        .filter(|path| path.is_absolute())
        .map(|path| {
            path.ancestors()
                .find_map(|above| {
                    let real = ish_data_plane::paths::canonicalize(above).ok()?;
                    let rest = path.strip_prefix(above).ok()?;
                    // `join("")` would end the path with a slash.
                    Some(if rest.as_os_str().is_empty() {
                        real
                    } else {
                        real.join(rest)
                    })
                })
                .unwrap_or_else(|| path.clone())
        })
        .collect();
    found.sort();
    found.dedup();
    found
}

/// The user's keys and logins, in the home folder. No setting changes this list. `~/.npmrc` may hold a login too and
/// is read: npm needs it to install.
const KEYS: [&str; 14] = [
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".config/gcloud",
    ".kube",
    ".config/gh",
    ".docker/config.json",
    ".netrc",
    ".git-credentials",
    ".cargo/credentials.toml",
    ".cargo/credentials",
    ".pypirc",
    ".gem/credentials",
];

/// The paths of the user's keys and logins, whose contents no confined command reads: in the home folder `env`
/// names, and in the one the system records when that is another.
pub(crate) fn key_paths(env: &BTreeMap<String, String>) -> Vec<PathBuf> {
    let mut homes: Vec<PathBuf> = home_folder(env).into_iter().chain(system_home()).collect();
    homes.dedup();
    homes
        .iter()
        .flat_map(|home| KEYS.map(|name| home.join(name)))
        .collect()
}

/// The folders of the repository `folder` is a linked worktree of (`git worktree add`), which `git` writes in
/// and which lie outside it. Empty for an ordinary checkout, and unless the repository itself records this
/// worktree: `.git` here is a file the confined commands can write, and it must not open just any folder.
pub(crate) fn linked_worktree_folders(folder: &Path) -> Vec<PathBuf> {
    let read = |path: PathBuf| {
        // A real file and a short one, so nothing planted here can hold the reader.
        let kind = std::fs::symlink_metadata(&path).ok()?;
        if !kind.is_file() || kind.len() > 16 * 1024 {
            return None;
        }
        let text = std::fs::read_to_string(&path).ok()?;
        Some(text.trim_end_matches(['\n', '\r']).to_owned())
    };
    let real = |path: PathBuf| ish_data_plane::paths::canonicalize(&path).ok();
    let find = || {
        let link = folder.join(".git");
        let own = real(folder.join(read(link.clone())?.strip_prefix("gitdir: ")?))?;
        // `<repository>/.git/worktrees/<name>`, which names the common folder and this worktree back.
        let worktrees = own.parent().filter(|p| p.ends_with("worktrees"))?;
        let common = real(own.join(read(own.join("commondir"))?))?;
        let back = PathBuf::from(read(own.join("gitdir"))?);
        let back = if back.is_absolute() {
            back
        } else {
            own.join(back) // `worktree.useRelativePaths`
        };
        let ours = real(back)? == real(link)? && worktrees.parent() == Some(common.as_path());
        let repository = common.join("HEAD").is_file() && common.join("objects").is_dir();
        (ours && repository).then_some(common)
    };
    // The worktree's own folder lies in the common one.
    find().into_iter().collect()
}

/// The variables that point programs at `temp`, the commands' own temporary folder: `TMPDIR` and the caches a
/// program must be able to write to work at all. A cache the user has set to a folder in `write` stays. The
/// user's other caches (`~/.cargo`, `~/go/pkg/mod`) are read where they are and not written: what a command left
/// there would run unconfined in another project.
pub(crate) fn environment(
    temp: &Path,
    write: &[PathBuf],
    env: &BTreeMap<String, String>,
) -> Vec<(String, String)> {
    let mut set: Vec<(String, String)> = ["TMPDIR", "TMP", "TEMP"]
        .map(|name| (name.to_owned(), temp.to_string_lossy().into_owned()))
        .into();
    for (name, folder) in [
        ("XDG_CACHE_HOME", "cache"),
        ("GOCACHE", "cache/go-build"),
        ("PIP_CACHE_DIR", "cache/pip"),
        ("NPM_CONFIG_CACHE", "cache/npm"),
    ] {
        let kept = env.get(name).is_some_and(|value| {
            let value = resolved(&[value.into()]);
            value.iter().any(|v| write.iter().any(|w| v.starts_with(w)))
        });
        if !kept {
            set.push((
                name.into(),
                temp.join(folder).to_string_lossy().into_owned(),
            ));
        }
    }
    set
}

/// What the model reads after the output of a confined command that failed: what held it, not whether that is why
/// it failed (the kernels tell no one what they refused), and the setting to change.
pub(crate) fn failure_note(
    settings: &ConfinementSettings,
    status: &ConfinementStatus,
    command: &str,
    may_ask: bool,
) -> String {
    let mut parts = vec![
        "writes only in the workspace folders and $TMPDIR, which also holds the package caches"
            .to_owned(),
    ];
    if status.network {
        parts.push("no network: no downloads and no localhost".to_owned());
    }
    let mut words = command.split(|c: char| !(c.is_alphanumeric() || matches!(c, '-' | '_')));
    if words.any(|word| matches!(word, "kill" | "pkill" | "killall")) {
        parts.push(
            "only what the same call started can be ended: stop a server in the call that started it, or ask the user to end the job"
                .to_owned(),
        );
    }
    if command.split_whitespace().next() == Some("git") {
        parts.push(
            "git's settings and hooks stay as they are, so git config and submodule changes may fail".to_owned(),
        );
    }
    if cfg!(target_os = "macos") {
        parts.push(MAC_TEMPORARY.to_owned());
    }
    if !settings.setting.is_empty() {
        parts.push(format!("set by {}", settings.setting));
    }
    if may_ask {
        parts
            .push("if it needs more, call again with `unconfined`: true and a `reason`".to_owned());
    }
    format!("[ran confined: {}]", parts.join("; "))
}

/// What still asks macOS itself for the temporary folder.
const MAC_TEMPORARY: &str =
    "programs that ask macOS for the temporary folder instead of reading $TMPDIR fail \
     (/usr/bin/mktemp by its full path, Swift and Objective-C tools, xcrun)";

/// A regular expression for `path` and all in it, in any case, and for nothing else. What cannot be written there (a
/// letter whose other case is another character's, a quote, which would end the expression) stands for any one
/// character or a few of the same name: a byte that is no `/`. (Text alone, so it is tested on every system.)
#[cfg(any(target_os = "macos", test))]
fn any_case(path: &Path) -> String {
    use std::fmt::Write;
    let mut out = String::from("^");
    for c in path.to_string_lossy().chars() {
        if c.is_ascii_alphabetic() {
            let _ = write!(
                out,
                "[{}{}]",
                c.to_ascii_lowercase(),
                c.to_ascii_uppercase()
            );
        } else if c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | ' ') {
            out.push(c);
        } else if ".()[]{}*+?^$|\\".contains(c) {
            let _ = write!(out, "\\{c}");
        } else if c.is_ascii_punctuation() && c != '"' {
            // Nothing special anywhere, but a backslash before some of them is.
            let _ = write!(out, "[{c}]");
        } else {
            // One character is several bytes there, and its other case may be of another length.
            out.push_str(if c.is_ascii() { "[^/]" } else { "[^/]+" });
        }
    }
    out + "(/|$)"
}

#[cfg(test)]
mod tests;
