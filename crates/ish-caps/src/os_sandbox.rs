use async_trait::async_trait;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::thread;
use std::time::Duration;

/// Requested execution restrictions for a sandbox host adapter.
///
/// This is a portable policy description. It does not itself create an OS
/// sandbox; adapters must assess it against capabilities and enforce the
/// resulting plan before launching untrusted work.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxProfile {
    /// Filesystem paths that the child may read. Empty means unrestricted reads.
    pub read_roots: Vec<String>,
    /// Filesystem paths that the child may modify. Empty means deny all writes.
    pub write_roots: Vec<String>,
    /// Whether the child may use the network. Defaults to denied.
    pub network: SandboxNetworkPolicy,
    pub limits: SandboxLimits,
    /// Minimum isolation level that must be provided by the selected backend.
    pub required_isolation: SandboxIsolationLevel,
}

impl Default for SandboxProfile {
    fn default() -> Self {
        Self {
            read_roots: Vec::new(),
            write_roots: Vec::new(),
            network: SandboxNetworkPolicy::Deny,
            limits: SandboxLimits::default(),
            required_isolation: SandboxIsolationLevel::None,
        }
    }
}

impl SandboxProfile {
    /// Validate and normalize root paths and resource limits for transport.
    pub fn normalize(self) -> Result<Self, String> {
        let mut normalized = self;
        normalized.read_roots = normalize_roots(normalized.read_roots, "read_roots")?;
        normalized.write_roots = normalize_roots(normalized.write_roots, "write_roots")?;
        normalized.limits.validate()?;
        Ok(normalized)
    }
}

fn normalize_roots(roots: Vec<String>, field: &str) -> Result<Vec<String>, String> {
    let mut normalized = Vec::with_capacity(roots.len());
    for root in roots {
        let trimmed = root.trim();
        if trimmed.is_empty() {
            return Err(format!("{field} entries must not be empty"));
        }
        let path = Path::new(trimmed);
        // A rooted path (`/a`) is absolute on every platform; on Windows `Path::is_absolute` also wants a drive.
        if !path.is_absolute() && !path.has_root() {
            return Err(format!(
                "{field} entries must be absolute paths: '{trimmed}'"
            ));
        }
        if path
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
        {
            return Err(format!(
                "{field} entries must not contain '.' or '..': '{trimmed}'"
            ));
        }
        let original = path.to_string_lossy().into_owned();
        let cleaned = if path.file_name().is_none() {
            // Preserve filesystem roots such as `/` and `C:\\`.
            original
        } else {
            original.trim_end_matches(['/', '\\']).to_string()
        };
        normalized.push(cleaned);
    }
    normalized.sort();
    normalized.dedup();
    Ok(normalized)
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SandboxNetworkPolicy {
    #[default]
    Deny,
    Allow,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxLimits {
    pub wall_time_ms: Option<u64>,
    pub cpu_time_seconds: Option<u64>,
    pub memory_bytes: Option<u64>,
    pub output_bytes: Option<u64>,
}

impl SandboxLimits {
    fn validate(&self) -> Result<(), String> {
        for (name, value) in [
            ("wall_time_ms", self.wall_time_ms),
            ("cpu_time_seconds", self.cpu_time_seconds),
            ("memory_bytes", self.memory_bytes),
            ("output_bytes", self.output_bytes),
        ] {
            if value == Some(0) {
                return Err(format!("{name} must be greater than zero when specified"));
            }
        }
        Ok(())
    }

    fn requested_capabilities(&self) -> Vec<&'static str> {
        let mut requested = Vec::new();
        if self.wall_time_ms.is_some() {
            requested.push("wall_time_limit");
        }
        if self.cpu_time_seconds.is_some() {
            requested.push("cpu_time_limit");
        }
        if self.memory_bytes.is_some() {
            requested.push("memory_limit");
        }
        if self.output_bytes.is_some() {
            requested.push("output_limit");
        }
        requested
    }
}

/// Isolation level advertised by a host adapter. This is a capability claim,
/// not cryptographic or OS-level proof that the backend enforces the policy.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum SandboxIsolationLevel {
    #[default]
    None,
    /// In-process capability-isolated runtime such as a WASM engine.
    Runtime,
    Process,
    Kernel,
    Container,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxCapabilities {
    /// Stable, implementation-defined identifier such as `landlock` or `job_object`.
    pub backend: Option<String>,
    pub isolation_level: SandboxIsolationLevel,
    pub read_roots: bool,
    /// Can enforce a write boundary, including deny-all when no roots are given.
    pub write_roots: bool,
    pub deny_network: bool,
    pub wall_time_limit: bool,
    pub cpu_time_limit: bool,
    pub memory_limit: bool,
    pub output_limit: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SandboxPlan {
    pub profile: SandboxProfile,
    pub backend: Option<String>,
    pub accepted: bool,
    /// Restrictions requested by the profile that the adapter cannot enforce.
    pub unsupported: Vec<String>,
    pub isolation_level: SandboxIsolationLevel,
}

/// Resolve a profile against host-advertised capabilities.
///
/// A plan with any unsupported requested restriction is rejected. Empty read
/// roots mean reads were not restricted; empty write roots request deny-all.
/// Adapters must not infer isolation from this assessment alone.
pub fn assess_sandbox_profile(
    profile: SandboxProfile,
    capabilities: &SandboxCapabilities,
) -> Result<SandboxPlan, String> {
    let profile = profile.normalize()?;
    let mut unsupported = Vec::new();
    if !profile.read_roots.is_empty() && !capabilities.read_roots {
        unsupported.push("read_roots".to_string());
    }
    // An empty writable-root list is still a requested deny-all policy.
    if !capabilities.write_roots {
        unsupported.push("write_roots".to_string());
    }
    if profile.network == SandboxNetworkPolicy::Deny && !capabilities.deny_network {
        unsupported.push("deny_network".to_string());
    }
    for name in profile.limits.requested_capabilities() {
        let supported = match name {
            "wall_time_limit" => capabilities.wall_time_limit,
            "cpu_time_limit" => capabilities.cpu_time_limit,
            "memory_limit" => capabilities.memory_limit,
            "output_limit" => capabilities.output_limit,
            _ => false,
        };
        if !supported {
            unsupported.push(name.to_string());
        }
    }
    if capabilities.isolation_level < profile.required_isolation {
        unsupported.push(format!(
            "required_isolation:{:?}",
            profile.required_isolation
        ));
    }
    unsupported.sort();
    unsupported.dedup();
    Ok(SandboxPlan {
        profile,
        backend: capabilities.backend.clone(),
        accepted: unsupported.is_empty(),
        unsupported,
        isolation_level: capabilities.isolation_level,
    })
}

/// A command request for a host-provided isolated execution backend.
///
/// The core validates the portable request and policy. The backend remains
/// responsible for actually enforcing the accepted profile at the OS or
/// service boundary.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SandboxExecutionRequest {
    pub profile: SandboxProfile,
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub working_directory: Option<String>,
    /// The standard input of the program, for the worker to give it: ish starts none for this request.
    #[serde(default)]
    pub stdin: Vec<u8>,
}

impl SandboxExecutionRequest {
    /// Normalize policy and reject malformed process inputs before dispatch.
    pub fn validate(self) -> Result<Self, String> {
        let mut request = self;
        request.profile = request.profile.normalize()?;
        if request.program.trim().is_empty() || request.program.contains('\0') {
            return Err("program must be non-empty and contain no NUL bytes".into());
        }
        if request.args.iter().any(|arg| arg.contains('\0')) {
            return Err("arguments must not contain NUL bytes".into());
        }
        for (key, value) in &request.env {
            if key.is_empty() || key.contains('=') || key.contains('\0') || value.contains('\0') {
                return Err(format!("invalid environment entry: {key:?}"));
            }
        }
        if let Some(cwd) = &request.working_directory {
            if cwd.trim().is_empty() || cwd.contains('\0') || !Path::new(cwd).is_absolute() {
                return Err("working_directory must be a non-empty absolute path".into());
            }
        }
        Ok(request)
    }
}

/// Result returned by an isolated worker. Output must already be bounded by
/// the backend; the core checks that returned bytes respect the requested cap.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SandboxExecutionResult {
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub timed_out: bool,
    #[serde(default)]
    pub output_truncated: bool,
    #[serde(default)]
    pub stdout: Vec<u8>,
    #[serde(default)]
    pub stderr: Vec<u8>,
}

/// Adapter contract for container, OS sandbox, or remote execution providers.
/// Capability declarations are host claims and do not prove enforcement.
#[async_trait]
pub trait IsolatedWorker: Send + Sync {
    fn capabilities(&self) -> SandboxCapabilities;

    /// Execute only after assessing the request profile. Implementations must
    /// enforce the profile during execution, including wall-time and output
    /// limits, and must not silently downgrade requested restrictions.
    async fn execute(
        &self,
        request: SandboxExecutionRequest,
    ) -> Result<SandboxExecutionResult, String>;
}

/// Assess, validate, and dispatch through an isolated-worker adapter.
///
/// A capability mismatch fails before any command is dispatched. Returned
/// output exceeding the requested cap is rejected as an adapter contract
/// violation (the command may already have run, so callers should treat this
/// as an execution with an invalid response, not as a safe retry signal).
pub async fn execute_with_isolated_worker<W: IsolatedWorker>(
    worker: &W,
    request: SandboxExecutionRequest,
) -> Result<(SandboxPlan, SandboxExecutionResult), String> {
    let request = request.validate()?;
    let plan = assess_sandbox_profile(request.profile.clone(), &worker.capabilities())?;
    if !plan.accepted {
        return Err(format!(
            "sandbox worker '{}' cannot enforce requested profile: {}",
            plan.backend.as_deref().unwrap_or("unknown"),
            plan.unsupported.join(", ")
        ));
    }
    let result = worker.execute(request.clone()).await?;
    if let Some(limit) = request.profile.limits.output_bytes {
        let output_size = result.stdout.len().saturating_add(result.stderr.len());
        if output_size as u64 > limit {
            return Err(format!(
                "sandbox worker returned {output_size} output bytes above the requested {limit}-byte limit"
            ));
        }
    }
    Ok((plan, result))
}

#[derive(Clone, Debug)]
pub struct LocalSandbox {
    pub root_dir: PathBuf,
    /// The folder relative paths start from and `bash` starts in ([`Self::with_working_dir`]).
    /// `None`: `root_dir`.
    working_dir: Option<PathBuf>,
    /// The workspace `root_dir` is a folder of, while a search runs there: the folder is opened
    /// through it, so a link put in its place leads nowhere outside.
    pub(crate) within: Option<PathBuf>,
    /// Settings for commands this sandbox runs without per-call values (`sandbox.create` fields).
    pub command_defaults: SandboxCommandDefaults,
    /// The host's statement that ish runs inside a container or VM that exists for this task
    /// (B.0). Defaults to false. When true the shell inherits the process environment (minus
    /// ish's credentials) and ish's file tools may use absolute paths outside the workspace.
    pub isolated: bool,
    /// Folder holding the full output of every tool result too large to inline (B.2).
    pub output_dir: PathBuf,
    /// The per-user folder `output_dir` lies under when ish chose it (Unix); checked to be owned by
    /// this user and owner-only before the first use. `None` for a folder the caller chose.
    pub(crate) private_root: Option<PathBuf>,
    /// Names of variables ish reads secrets from, besides the standard provider key variables;
    /// they and every variable sharing a value with them are kept out of the shell (B.1).
    pub secret_env_vars: Vec<String>,
    /// ish's own files and folders (canonical), which `grep` leaves out: they hold the text of other sessions.
    pub own_files: Vec<PathBuf>,
    /// Names of more model provider key variables (B.1): kept out of the shell like
    /// `secret_env_vars`, but a value too short to be a real key (a placeholder) is not looked for
    /// in other variables ([`crate::shell::child_environment`]).
    pub provider_key_vars: Vec<String>,
    /// The limits of `bash` calls, in place of those of `command_defaults`.
    pub command_limits: Option<ProcessLimits>,
    /// Launches `bash` tool calls. `None`: the job supervisor, created at the first call (its
    /// own fallback is process-group-only control).
    pub shell_launcher: Option<std::sync::Arc<dyn crate::shell::ShellLauncher>>,
    /// What `bash` calls and `execute_process` are confined to by the OS; `None` (the default): nothing. See [`crate::confine`].
    pub confinement: Option<std::sync::Arc<crate::confine::ConfinementSettings>>,
    /// Folders of ish's own besides the ones it always has (a chosen config folder, logs): no confined command
    /// and no file tool reads or changes them.
    pub own_folders: Vec<PathBuf>,
    /// This is the sandbox of the one command a person or a rule let out of its session's confinement.
    let_out: bool,
    default_launcher:
        std::sync::Arc<std::sync::OnceLock<std::sync::Arc<crate::jobs::SupervisorLauncher>>>,
    /// Path of the full-output file of the latest `bash` call (for the `tool_end` event).
    pub last_output_path: std::sync::Arc<parking_lot::Mutex<Option<PathBuf>>>,
    /// Checked by the file tools at safe points; a tool call sets a fresh one on its own copy of
    /// the sandbox and raises it when the call is cancelled.
    pub(crate) interrupt: crate::file_tools::Interrupt,
    /// The tool the omission marker of a capped result names for reading the stored output:
    /// `read` unless the run mounted the output-folder reader under another name.
    pub(crate) output_reader_name: Option<String>,
    /// Masks what one call stores: that of the session the call is made in, taken along to the
    /// thread its file work runs on.
    pub(crate) output_masker: Option<crate::output_mask::OutputMasker>,
    /// Set while the output folder is one ish chose for this sandbox (not `with_output_dir`, not a
    /// session's): shared by every copy of the sandbox, it removes the folder when the last copy
    /// is dropped (an SDK handle really closed, a run's sandbox gone).
    output_owner: Option<std::sync::Arc<OutputFolderOwner>>,
}

/// Removes a sandbox's own output folder when the last copy of the sandbox is dropped, with the
/// same checks as a deleted session's folder (only that folder under the output root, links never
/// followed). Kept when the sandbox is isolated, whose background jobs may outlive it and keep
/// logging there, and while any job of its own supervisor is still running: the sweep of a later
/// process removes such a folder once nobody holds it (`output_lock`).
#[derive(Debug)]
struct OutputFolderOwner {
    name: String,
    /// Held from the folder's creation on; `None` before that, or when the folder cannot be locked.
    lock: parking_lot::Mutex<Option<crate::output_lock::FolderLock>>,
    isolated: std::sync::atomic::AtomicBool,
    launcher: std::sync::Arc<std::sync::OnceLock<std::sync::Arc<crate::jobs::SupervisorLauncher>>>,
}

impl OutputFolderOwner {
    /// Marks `folder`, just made or used again, as in use by this process. A folder that cannot be
    /// locked is used all the same.
    fn hold(&self, folder: &Path) {
        let mut lock = self.lock.lock();
        if !lock.as_ref().is_some_and(|lock| lock.in_place()) {
            *lock = crate::output_lock::FolderLock::hold(folder).ok();
        }
    }
}

impl Drop for OutputFolderOwner {
    fn drop(&mut self) {
        // Let go of the folder first: Windows removes no file this process has open.
        self.lock.get_mut().take();
        if self.name.is_empty() || self.isolated.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        if let Some(launcher) = self.launcher.get() {
            let running = launcher.controller().jobs_now().iter().any(|job| {
                matches!(
                    job.state,
                    crate::jobs::JobState::Running | crate::jobs::JobState::Orphaned
                )
            });
            if running {
                return;
            }
        }
        let removed = remove_output_folder(&self.name);
        // Windows: the supervisor of a call that just ended has the lock file open until it exits, moments later.
        #[cfg(windows)]
        {
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
            let mut removed = removed;
            while removed.is_err() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
                removed = remove_output_folder(&self.name);
            }
        }
        #[cfg(not(windows))]
        let _ = removed;
    }
}

/// Timeout, in seconds, of a sandbox command run without an explicit or per-sandbox timeout.
pub const DEFAULT_SANDBOX_COMMAND_TIMEOUT_SECONDS: f64 = 30.0;

/// Per-sandbox command settings, set when the sandbox is created. `None` keeps the Rust default:
/// a 30 second timeout and no CPU or memory limit. A limit of 0 means no limit; a positive limit
/// is strict (a command whose limit cannot be applied fails).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SandboxCommandDefaults {
    pub default_timeout: Option<f64>,
    pub max_cpu_seconds: Option<u64>,
    pub max_memory_bytes: Option<u64>,
}

impl SandboxCommandDefaults {
    /// The timeout, in seconds, of a command run without its own timeout.
    pub fn timeout_seconds(&self) -> f64 {
        self.default_timeout
            .unwrap_or(DEFAULT_SANDBOX_COMMAND_TIMEOUT_SECONDS)
    }

    /// The resource limits of a command run without its own limits.
    pub fn limits(&self) -> ProcessLimits {
        let cpu_time_seconds = self.max_cpu_seconds.filter(|seconds| *seconds > 0);
        let memory_bytes = self.max_memory_bytes.filter(|bytes| *bytes > 0);
        ProcessLimits {
            cpu_time_seconds,
            memory_bytes,
            strict_cpu: cpu_time_seconds.is_some(),
            strict_memory: memory_bytes.is_some(),
        }
    }
}

/// Resource limits applied to a shell process before it executes.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ProcessLimits {
    pub cpu_time_seconds: Option<u64>,
    pub memory_bytes: Option<u64>,
    pub strict_cpu: bool,
    pub strict_memory: bool,
}

/// Shared best-effort limits used by the higher-level process-sandbox API.
pub const DEFAULT_PROCESS_SANDBOX_CPU_SECONDS: u64 = 15;
pub const DEFAULT_PROCESS_SANDBOX_MEMORY_BYTES: u64 = 512 * 1024 * 1024;

impl ProcessLimits {
    /// Resolve process-sandbox defaults while preserving explicit opt-outs and
    /// strictness for caller-supplied limits.
    pub fn process_sandbox(
        cpu_time_seconds: Option<u64>,
        memory_bytes: Option<u64>,
        strict_cpu: bool,
        strict_memory: bool,
        disable_cpu_limit: bool,
        disable_memory_limit: bool,
    ) -> Self {
        Self {
            cpu_time_seconds: if disable_cpu_limit {
                None
            } else {
                cpu_time_seconds.or(Some(DEFAULT_PROCESS_SANDBOX_CPU_SECONDS))
            },
            memory_bytes: if disable_memory_limit {
                None
            } else {
                memory_bytes.or(Some(DEFAULT_PROCESS_SANDBOX_MEMORY_BYTES))
            },
            strict_cpu,
            strict_memory,
        }
    }
}

/// Captured shell process result. Output is decoded lossily as UTF-8 so the
/// JSON ABI can carry arbitrary process output without failing serialization.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProcessExecution {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation_backend: Option<String>,
}

/// The per-user folder under which ish keeps stored tool output on Unix: `<temp>/ish-<uid>`,
/// owner-only, so users who share a temp folder (`/tmp`) each have their own. Windows has a
/// per-user temp folder already and keeps `<temp>/ish-tool-output`.
pub(crate) fn per_user_root() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        Some(per_user_root_in(
            &std::env::temp_dir(),
            crate::private::own_uid(),
        ))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg(unix)]
pub(crate) fn per_user_root_in(temp: &Path, uid: u32) -> PathBuf {
    temp.join(format!("ish-{uid}"))
}

/// Where ish keeps its own data named `name` in the temp folder: `<temp>/ish-<uid>/<name>` on Unix (inside
/// the per-user folder), `<temp>/ish-<name>` on Windows, whose temp folder is per-user already. Nothing is
/// created here: whatever creates the folder first makes sure of the per-user folder
/// ([`ensure_user_temp_root`]).
pub fn user_temp_dir(name: &str) -> PathBuf {
    match per_user_root() {
        Some(root) => root.join(name),
        None => std::env::temp_dir().join(format!("ish-{name}")),
    }
}

/// Before creating `path`: when it lies in the per-user folder (Unix), that folder is made owner-only when
/// missing and refused when it is not a real folder this user owns (a link, or one another user made first)
/// or others could write in it. Windows: nothing is checked; the temp folder is the user's own unless `TEMP`
/// names a shared one, and what ish creates there inherits that folder's access.
pub(crate) fn ensure_user_temp_root(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    if let Some(root) = per_user_root() {
        ensure_user_temp_root_in(path, &root, crate::private::own_uid())?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(unix)]
fn ensure_user_temp_root_in(path: &Path, root: &Path, uid: u32) -> std::io::Result<()> {
    if lies_in(path, root) {
        crate::private::ensure_user_dir(root, uid)?;
    }
    Ok(())
}

/// Whether `path` lies in the per-user folder `root`, however either is spelled: the folders above `root` are
/// compared canonically (the temp folder may be reached through a link, `/tmp` is `/private/tmp` on macOS, and
/// `path` may hold `..`), while `root` itself is never followed, since it may be a link someone planted.
#[cfg(unix)]
fn lies_in(path: &Path, root: &Path) -> bool {
    let absolute = match std::env::current_dir() {
        Ok(cwd) if path.is_relative() => cwd.join(path),
        _ => path.to_path_buf(),
    };
    if absolute.starts_with(root) {
        return true;
    }
    let (Some(above), Some(name)) = (root.parent(), root.file_name()) else {
        return false;
    };
    let Ok(above) = above.canonicalize() else {
        return false;
    };
    let mut lexical = PathBuf::new();
    for part in absolute.components() {
        match part {
            std::path::Component::ParentDir => {
                lexical.pop();
            }
            std::path::Component::CurDir => {}
            other => lexical.push(other),
        }
    }
    [absolute.as_path(), lexical.as_path()]
        .iter()
        .any(|spelling| {
            spelling.ancestors().any(|a| {
                a.file_name() == Some(name)
                    && a.parent()
                        .and_then(|p| p.canonicalize().ok())
                        .is_some_and(|p| p == above)
            })
        })
}

#[cfg(all(test, unix))]
mod user_temp_root_tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    /// A per-user folder that is not this user's is refused however the path into it is spelled: through a
    /// link to the temp folder, or with `..` in it.
    #[test]
    fn a_path_into_the_per_user_folder_is_checked_however_it_is_spelled() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temp.path().canonicalize().unwrap();
        let uid = std::fs::metadata(&temp_path).unwrap().uid();
        // Ours, so asking as another user finds it is "someone else's".
        let root = temp_path.join(format!("ish-{}", uid + 1));
        std::fs::create_dir(&root).unwrap();
        let alias = temp_path.join("alias");
        std::os::unix::fs::symlink(&temp_path, &alias).unwrap();
        std::fs::create_dir(temp_path.join("x")).unwrap();
        let spellings = [
            root.join("jobs"),
            alias.join(format!("ish-{}", uid + 1)).join("jobs"),
            temp_path
                .join("x")
                .join("..")
                .join(format!("ish-{}", uid + 1))
                .join("jobs"),
            temp_path
                .join("missing")
                .join("..")
                .join(format!("ish-{}", uid + 1))
                .join("jobs"),
        ];
        for path in spellings {
            let error = ensure_user_temp_root_in(&path, &root, uid + 1).unwrap_err();
            assert!(
                error.to_string().contains("another user"),
                "{}: {error}",
                path.display()
            );
            // The same folder named through the link is checked too.
            let error =
                ensure_user_temp_root_in(&path, &alias.join(format!("ish-{}", uid + 1)), uid + 1)
                    .unwrap_err();
            assert!(
                error.to_string().contains("another user"),
                "{}: {error}",
                path.display()
            );
        }
        // Elsewhere: nothing to check.
        ensure_user_temp_root_in(&temp_path.join("x").join("jobs"), &root, uid + 1).unwrap();
    }

    /// The per-user folder itself is never followed: a link planted in its place still names the per-user
    /// folder, and is refused.
    #[test]
    fn a_link_planted_as_the_per_user_folder_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temp.path().canonicalize().unwrap();
        let uid = std::fs::metadata(&temp_path).unwrap().uid();
        let elsewhere = temp_path.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let root = temp_path.join(format!("ish-{uid}"));
        std::os::unix::fs::symlink(&elsewhere, &root).unwrap();
        let error = ensure_user_temp_root_in(&root.join("jobs"), &root, uid).unwrap_err();
        assert!(error.to_string().contains("not a folder"), "{error}");
    }
}

/// `<root>/tool-output/<name>` under the per-user root, else `<temp>/ish-tool-output/<name>`.
fn output_root(name: &str) -> PathBuf {
    user_temp_dir("tool-output").join(name)
}

/// The longest encoded id a session folder name keeps whole; a longer one is cut and followed by
/// a hash of the full id.
const SESSION_NAME_MAX_ENCODED: usize = 100;

/// A folder name for a session id, one per id: lowercase ASCII letters, digits, `-` and `_` as
/// they are, any other character (ASCII uppercase included, so two ids differing only in case get
/// distinct folders on a file system that ignores case) as `%` and six hex digits (fixed width, so
/// the encoding is injective), so an id never names a path outside the output root. An encoding longer than 100 bytes keeps its
/// first 100 bytes, then `~` and 16 hex digits of the SHA-256 of the full id: `~` never appears in
/// an uncut name, and two ids with the same first 100 bytes get different names.
pub(crate) fn session_folder_name(id: &str) -> String {
    let mut encoded = String::new();
    for ch in id.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-' || ch == '_' {
            encoded.push(ch);
        } else {
            encoded.push_str(&format!("%{:06x}", ch as u32));
        }
    }
    if encoded.len() > SESSION_NAME_MAX_ENCODED {
        use sha2::Digest;
        let digest = sha2::Sha256::digest(id.as_bytes());
        let hash: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
        // The encoding is ASCII, so any byte index is a character boundary.
        encoded.truncate(SESSION_NAME_MAX_ENCODED);
        encoded.push('~');
        encoded.push_str(&hash);
    }
    format!("session-{encoded}")
}

/// The output folder of session `id` in the temporary folder.
pub(crate) fn session_output_root(id: &str) -> PathBuf {
    output_root(&session_folder_name(id))
}

/// The canonical path of the folder `cwd` names, a relative one in the first of `roots`. It must
/// exist and, with `..` and links resolved, lie in one of `roots`.
pub fn working_dir_in(roots: &[&Path], cwd: &str) -> Result<PathBuf, String> {
    let first = roots.first().ok_or("no folder is allowed")?;
    let joined = first.join(cwd);
    let remote = |root: &&Path| {
        network_or_device_path(cwd, root)
            .or_else(|| link_to_network_path(&joined, root))
            .is_some()
    };
    // Resolving such a path would contact the server it names.
    let resolved = if cfg!(windows) && roots.iter().all(remote) {
        None
    } else {
        ish_data_plane::paths::canonicalize(&joined)
            .ok()
            .filter(|path| path.is_dir())
    };
    let resolved = resolved.ok_or_else(|| format!("cwd '{cwd}' is not an existing folder"))?;
    let inside = |root: &&Path| {
        let root = ish_data_plane::paths::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        ish_data_plane::paths::strip_canonical_prefix(&resolved, &root).is_some()
    };
    if roots.iter().any(inside) {
        return Ok(resolved);
    }
    let named: Vec<String> = roots.iter().map(|r| format!("'{}'", r.display())).collect();
    Err(format!("cwd '{cwd}' is outside {}", named.join(", ")))
}

impl LocalSandbox {
    pub fn new(root_dir: &str) -> Self {
        let p = Path::new(root_dir);
        let _ = fs::create_dir_all(p);
        let canon = ish_data_plane::paths::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        crate::own_program::commands_write_in(&canon);
        let folder = uuid::Uuid::new_v4().simple().to_string();
        let default_launcher: std::sync::Arc<std::sync::OnceLock<_>> = Default::default();
        Self {
            root_dir: canon,
            working_dir: None,
            within: None,
            command_defaults: SandboxCommandDefaults::default(),
            command_limits: None,
            isolated: false,
            output_dir: output_root(&folder),
            private_root: per_user_root(),
            secret_env_vars: Vec::new(),
            own_files: Vec::new(),
            provider_key_vars: Vec::new(),
            shell_launcher: None,
            confinement: None,
            own_folders: Vec::new(),
            let_out: false,
            output_owner: Some(std::sync::Arc::new(OutputFolderOwner {
                name: folder,
                lock: Default::default(),
                isolated: false.into(),
                launcher: default_launcher.clone(),
            })),
            default_launcher,
            last_output_path: Default::default(),
            interrupt: Default::default(),
            output_reader_name: None,
            output_masker: None,
        }
    }

    /// The sandbox working in `cwd`, a folder of its root: the base of every relative path and the
    /// folder `bash` starts in. The root stays the boundary.
    pub fn with_working_dir(mut self, cwd: &str) -> Result<Self, String> {
        self.working_dir = Some(working_dir_in(&[&self.root_dir], cwd)?);
        Ok(self)
    }

    /// The folder relative paths start from: the root, unless [`Self::with_working_dir`] set one.
    pub fn working_dir(&self) -> &Path {
        self.working_dir.as_deref().unwrap_or(&self.root_dir)
    }

    /// This sandbox rooted at `dir`, for a search that runs there.
    pub(crate) fn rooted_at(&self, dir: PathBuf) -> Self {
        let mut scoped = self.clone();
        let inside = ish_data_plane::paths::strip_canonical_prefix(&dir, &self.root_dir).is_some();
        scoped.within = inside.then(|| self.root_dir.clone());
        scoped.working_dir = None;
        scoped.root_dir = dir;
        scoped
    }

    /// Declare whether ish runs inside a container or VM that exists for this task (B.0).
    pub fn with_isolated(mut self, isolated: bool) -> Self {
        self.isolated = isolated;
        if let Some(owner) = &self.output_owner {
            owner
                .isolated
                .store(isolated, std::sync::atomic::Ordering::SeqCst);
        }
        self
    }

    /// Store full tool outputs in `dir` (created when first used).
    pub fn with_output_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.output_dir = dir.into();
        self.private_root = None;
        // A folder the caller chose is never removed.
        self.disown_output_folder();
        self
    }

    /// Store full tool outputs in the folder of session `id` under the per-user output root: the
    /// same folder for every sandbox built for that session (each turn, and after a restart), so a
    /// path stored in one turn stays readable in the next.
    pub fn with_session_output_dir(mut self, id: &str) -> Self {
        self.output_dir = session_output_root(id);
        self.private_root = per_user_root();
        // Kept across turns; removed when the session is deleted (`remove_session_output_dir`).
        self.disown_output_folder();
        self
    }

    /// The output folder was just made or used again: this process holds it when it is the sandbox's own, and
    /// the first folder a process makes under the output root has the ones nobody uses any more removed.
    pub(crate) fn output_folder_ready(&self, folder: &Path) {
        if let Some(owner) = &self.output_owner {
            owner.hold(folder);
        }
        if self.output_dir.parent() == Some(user_temp_dir("tool-output").as_path()) {
            crate::output_lock::sweep_once(output_base);
        }
    }

    /// Stops this sandbox removing an output folder it did not choose: the random folder `new`
    /// named is dropped unused, so nothing is removed.
    fn disown_output_folder(&mut self) {
        if let Some(owner) = self.output_owner.take() {
            if let Ok(mut owner) = std::sync::Arc::try_unwrap(owner) {
                owner.name.clear();
            }
        }
    }

    /// Masks what is in the output folder of session `id` and nobody writes, now that the secrets of
    /// its agent are known ([`crate::output_mask`]).
    pub fn mask_session_output_dir(id: &str, masker: &ish_data_plane::redact::Redactor) {
        if let Ok(Some(base)) = output_base() {
            let folder = base.join(session_folder_name(id));
            use crate::output_mask::{mask_folder, Reach, Trust};
            mask_folder(&folder, masker, Reach::Session, Trust::Process);
        }
    }

    /// Removes the output folder of session `id` (the one [`with_session_output_dir`] names), for
    /// a deleted session. Only that folder is ever removed: it must be a real folder (a link is
    /// never followed) directly inside the output root, whose folders must be real folders too
    /// and, on Unix, the per-user root must belong to this user. `Ok(false)` when there is none.
    /// After `Ok` it is gone, whatever was at work in it, and nothing in this process makes it again.
    ///
    /// [`with_session_output_dir`]: Self::with_session_output_dir
    pub fn remove_session_output_dir(id: &str) -> std::io::Result<bool> {
        let name = session_folder_name(id);
        crate::output_gone::retire(&output_root(&name));
        remove_output_folder(&name)
    }

    /// Removes the temporary folder confined commands of session `id` used, once the session closed and its jobs
    /// ended. The stored outputs stay, and a session loaded again gets a new temporary folder.
    pub fn remove_session_temp_dir(id: &str) -> std::io::Result<()> {
        match output_base()? {
            Some(base) => crate::confine::remove_call_folders(&base.join(session_folder_name(id))),
            None => Ok(()),
        }
    }

    /// [`Self::remove_session_temp_dir`] for a sandbox whose output folder the caller chose, which is kept.
    pub fn remove_temp_dir(&self) -> std::io::Result<()> {
        crate::confine::remove_call_folders(&self.output_dir)
    }
}

/// Removes `<output root>/<name>`, the output folder ish chose for a sandbox or a session: only
/// that folder, which must be a real folder (a link is never followed) directly inside the output
/// root, whose folders must be real folders too; on Unix the per-user root must belong to this
/// user. `Ok(false)` when there is none.
fn remove_output_folder(name: &str) -> std::io::Result<bool> {
    let Some(base) = output_base()? else {
        return Ok(false);
    };
    let folder = base.join(name);
    let left = crate::output_gone::remove_aside(&folder)?;
    if real_folder(&folder)?.is_none() {
        return Ok(left);
    }
    let canonical_base = ish_data_plane::paths::canonicalize(&base)?;
    let canonical = ish_data_plane::paths::canonicalize(&folder)?;
    if canonical.parent() != Some(canonical_base.as_path())
        || canonical.file_name() != Some(std::ffi::OsStr::new(name))
    {
        return Err(refuse_folder(format!(
            "{} is not the sandbox's own output folder",
            folder.display()
        )));
    }
    // Does not follow links inside the folder either.
    crate::output_gone::remove(&canonical)?;
    Ok(true)
}

fn refuse_folder(what: String) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::PermissionDenied, what)
}

/// The metadata of the real folder at `path` (a link is refused, never followed); `None` when there is none.
pub(crate) fn real_folder(path: &Path) -> std::io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => Ok(Some(meta)),
        Ok(_) => Err(refuse_folder(format!(
            "{} is not a folder; it is left alone",
            path.display()
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The folder that holds this user's output folders, checked as [`remove_output_folder`] says; `None` when it
/// does not exist.
pub(crate) fn output_base() -> std::io::Result<Option<PathBuf>> {
    let base = match per_user_root() {
        Some(root) => {
            let Some(_meta) = real_folder(&root)? else {
                return Ok(None);
            };
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if _meta.uid() != crate::private::own_uid() {
                    return Err(refuse_folder(format!(
                        "{} belongs to another user",
                        root.display()
                    )));
                }
            }
            root.join("tool-output")
        }
        None => std::env::temp_dir().join("ish-tool-output"),
    };
    Ok(real_folder(&base)?.map(|_| base))
}

impl LocalSandbox {
    /// Name `reader` in the omission marker of capped results as the tool that reads a stored
    /// output (the run mounted the output-folder reader under that name).
    pub fn with_output_reader_name(mut self, reader: impl Into<String>) -> Self {
        self.output_reader_name = Some(reader.into());
        self
    }

    /// Name more variables ish reads secrets from; the shell never sees them (B.1).
    pub fn with_secret_env_vars(mut self, names: Vec<String>) -> Self {
        self.secret_env_vars = names;
        self
    }

    /// Name more model provider key variables; the shell never sees them (B.1).
    pub fn with_provider_key_vars(mut self, names: Vec<String>) -> Self {
        self.provider_key_vars = names;
        self
    }

    /// Run `bash` tool calls through `launcher` instead of the job supervisor.
    pub fn with_shell_launcher(
        mut self,
        launcher: std::sync::Arc<dyn crate::shell::ShellLauncher>,
    ) -> Self {
        self.shell_launcher = Some(launcher);
        self
    }

    /// Confine every command (`bash` and `execute_process`) as `settings` says. A command on a machine that cannot do it fails.
    /// Where its folders lie is settled here: a later call finds a link in the place of one, and is refused.
    pub fn with_confinement(mut self, mut settings: crate::confine::ConfinementSettings) -> Self {
        let settled = self.confinement.take();
        for folder in &mut settings.folders {
            // Not again when this sandbox had it already.
            if settled.as_ref().is_some_and(|s| s.folders.contains(folder)) {
                continue;
            }
            *folder = crate::confine::settled(folder);
        }
        for folder in settings.folders.iter().chain([&self.root_dir]) {
            crate::own_program::confined_commands_write_in(folder);
        }
        self.confinement = Some(std::sync::Arc::new(settings));
        self
    }

    /// More folders of ish's own, closed to file tools and confined commands ([`Self::own_folders`]).
    pub fn with_own_folders(mut self, folders: Vec<PathBuf>) -> Self {
        // One named from the folder ish was started in, too.
        let full = |folder: PathBuf| std::path::absolute(&folder).unwrap_or(folder);
        self.own_folders = folders.into_iter().map(full).collect();
        self
    }

    /// ish's own folders as they are on the disk.
    fn closed_folders(&self) -> Vec<PathBuf> {
        let env = crate::shell::process_environment();
        crate::confine::resolved(&crate::confine::own_folders(&self.own_folders, &env))
    }

    /// Refuses `resolved` (named `shown`) in one of ish's own folders, which hold its settings, credentials and
    /// sessions, whatever `isolated` says. This sandbox's stored outputs are open, and so is a workspace that lies
    /// in such a folder.
    pub(crate) fn refuse_own_folder(&self, resolved: &Path, shown: &str) -> Result<(), String> {
        let lies_in = |folder: &Path| {
            ish_data_plane::paths::strip_canonical_prefix(resolved, folder).is_some()
        };
        let closed = self.closed_folders().iter().any(|folder| {
            let holds_root = ish_data_plane::paths::strip_canonical_prefix(&self.root_dir, folder);
            let in_root = holds_root.is_some() && lies_in(&self.root_dir);
            crate::workspace::lies_in_own(resolved, folder) && !in_root
        });
        let output = || ish_data_plane::paths::canonicalize(&self.output_dir);
        if closed && !output().is_ok_and(|output| lies_in(&output)) {
            return Err(format!(
                "Access denied: '{shown}' is in one of ish's own folders."
            ));
        }
        Ok(())
    }

    /// What a walk of the workspace leaves out, relative to it: the output folder and ish's own.
    fn left_out_of_walks(&self) -> Vec<PathBuf> {
        let mut folders = self.closed_folders();
        folders.extend(ish_data_plane::paths::canonicalize(&self.output_dir));
        let relative = folders.iter().filter_map(|folder| {
            ish_data_plane::paths::strip_canonical_prefix(folder, &self.root_dir)
                .filter(|relative| !relative.as_os_str().is_empty())
                .map(Path::to_path_buf)
        });
        relative.collect()
    }

    /// What confines the next command: this sandbox's own confinement, else that of the session it is run for. Of two
    /// the sandbox's own holds, without the network when either refuses it.
    pub(crate) fn confinement_now(
        &self,
    ) -> Option<std::sync::Arc<crate::confine::ConfinementSettings>> {
        if self.let_out {
            return None;
        }
        let session = crate::jobs::current_job_owner().and_then(|owner| owner.confinement());
        match (self.confinement.clone(), session) {
            (Some(own), Some(session)) if session.network == SandboxNetworkPolicy::Deny => {
                let mut settings = (*own).clone();
                settings.network = SandboxNetworkPolicy::Deny;
                Some(std::sync::Arc::new(settings))
            }
            (own, session) => own.or(session),
        }
    }

    /// Whether a command of this sandbox may ask to run outside its session's confinement now. Confinement of the
    /// sandbox's own has no way out.
    pub fn may_ask(&self) -> bool {
        self.confinement.is_none()
            && crate::jobs::current_job_owner()
                .and_then(|owner| owner.sandbox)
                .is_some_and(|sandbox| sandbox.may_ask())
    }

    /// What confinement of the sandbox's own does for its commands, whatever a session says; `None` without any.
    pub fn own_confinement(&self) -> Option<ish_data_plane::events::CallConfinement> {
        let own = self.confinement.as_ref()?;
        Some(if crate::confine::status().files {
            crate::confine::enforced(own.network)
        } else {
            ish_data_plane::events::CallConfinement::without_backend(
                crate::confine::SandboxMode::Workspace,
            )
        })
    }

    /// The same sandbox (workspace, output folder, jobs) without confinement of its own. That of the session a command
    /// runs for still holds.
    pub fn unconfined(&self) -> Self {
        LocalSandbox {
            confinement: None,
            ..self.clone()
        }
    }

    /// The same sandbox for the one command that was let out of its session's confinement.
    pub(crate) fn let_out(&self) -> Self {
        LocalSandbox {
            let_out: true,
            ..self.clone()
        }
    }

    /// The launcher `bash` calls use: the one set with `with_shell_launcher`, else the job
    /// supervisor over `<output_dir>/jobs`, built once and shared by clones of this sandbox.
    pub fn launcher(&self) -> std::sync::Arc<dyn crate::shell::ShellLauncher> {
        if let Some(launcher) = &self.shell_launcher {
            return launcher.clone();
        }
        self.default_launcher()
    }

    fn default_launcher(&self) -> std::sync::Arc<crate::jobs::SupervisorLauncher> {
        self.default_launcher
            .get_or_init(|| {
                std::sync::Arc::new(crate::jobs::SupervisorLauncher::new(
                    crate::jobs::JobsConfig::new(self.output_dir.join("jobs"), self.isolated),
                ))
            })
            .clone()
    }

    /// A sandbox whose default supervisor launcher uses `controller`, for tests that set its hooks.
    #[doc(hidden)]
    pub fn with_job_controller(self, controller: crate::jobs::JobController) -> Self {
        let launcher = crate::jobs::SupervisorLauncher::from_controller(controller);
        let _ = self.default_launcher.set(std::sync::Arc::new(launcher));
        self
    }

    /// The default supervisor's job controller (`jobs()`, `end_job`, `close_session`, events);
    /// with a custom launcher, which `bash` then uses, `None` until `execute` ran a command under it.
    pub fn job_controller(&self) -> Option<crate::jobs::JobController> {
        if self.shell_launcher.is_none() {
            self.default_launcher();
        }
        self.default_launcher.get().map(|l| l.controller())
    }

    /// A sandbox whose commands use `defaults` when a call gives no timeout or limits.
    pub fn with_command_defaults(mut self, defaults: SandboxCommandDefaults) -> Self {
        self.command_defaults = defaults;
        self
    }

    /// A sandbox whose `bash` calls run under exactly `limits`.
    pub fn with_command_limits(mut self, limits: ProcessLimits) -> Self {
        self.command_limits = Some(limits);
        self
    }

    /// The OS sandbox this machine confines commands with ([`crate::confine::status`]), if it has one.
    pub fn kernel_isolation_backend(&self) -> Option<&'static str> {
        crate::confine::status().backend
    }

    pub fn resolve(&self, rel: &str) -> Result<PathBuf, String> {
        self.refuse_network_path(rel)?;
        let resolved = self.resolve_unchecked(rel);
        if ish_data_plane::paths::strip_canonical_prefix(&resolved, &self.root_dir).is_none() {
            return Err(format!(
                "Access denied: '{}' outside '{}'.",
                rel,
                self.root_dir.display()
            ));
        }
        self.refuse_own_folder(&resolved, rel)?;
        Ok(resolved)
    }

    /// Refuses, on Windows and before any file-system call, a path to a network share or a device
    /// (`\\server\share\…`, `//server/share/…`, `\\?\…`, `\\.\…`) unless it is on the share the
    /// workspace itself is on, and a path with a link to such a place: resolving such a path would make Windows contact the named server
    /// (with the user's credentials) or open the device before the workspace check could refuse it.
    pub(crate) fn refuse_network_path(&self, rel: &str) -> Result<(), String> {
        if !cfg!(windows) {
            return Ok(());
        }
        let named = network_or_device_path(rel, &self.root_dir).map(|prefix| ("names", prefix));
        let found = named.or_else(|| {
            let target = link_to_network_path(&self.absolute(rel), &self.root_dir)?;
            Some(("leads through a link to", target))
        });
        match found {
            Some((how, prefix)) => Err(format!(
                "Access denied: '{rel}' {how} a network or device path ({prefix}); use a path inside '{}'.",
                self.root_dir.display()
            )),
            None => Ok(()),
        }
    }

    /// The absolute path `rel` names (symlinks and `..` resolved), wherever it lies. A path that
    /// does not exist yet is resolved component by component: every symlink on the way is
    /// followed, the last component included, also when its target does not exist (a dangling
    /// link names the place a write through it would create), so the result is where an open or
    /// create of `rel` would land.
    pub(crate) fn resolve_unchecked(&self, rel: &str) -> PathBuf {
        let joined = self.absolute(rel);
        ish_data_plane::paths::canonicalize(&joined)
            .unwrap_or_else(|_| resolve_through_links(&joined))
    }

    /// `rel` in the working folder, or itself when it is absolute; nothing is resolved.
    fn absolute(&self, rel: &str) -> PathBuf {
        self.working_dir().join(rel)
    }

    fn rooted_path(&self, rel: &str) -> Result<PathBuf, String> {
        let resolved = self.resolve(rel)?;
        let relative = ish_data_plane::paths::strip_canonical_prefix(&resolved, &self.root_dir)
            .map(Path::to_path_buf)
            .ok_or_else(|| format!("Access denied: '{}' outside sandbox root.", rel))?;
        Ok(if relative.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            relative
        })
    }

    fn root_handle(&self) -> Result<cap_std::fs::Dir, String> {
        let ambient = cap_std::ambient_authority;
        let inner = self.within.as_ref().and_then(|root| {
            let relative = ish_data_plane::paths::strip_canonical_prefix(&self.root_dir, root)?;
            Some((root, relative)).filter(|(_, relative)| !relative.as_os_str().is_empty())
        });
        match inner {
            Some((root, relative)) => cap_std::fs::Dir::open_ambient_dir(root, ambient())
                .and_then(|root| root.open_dir(relative)),
            None => cap_std::fs::Dir::open_ambient_dir(&self.root_dir, ambient()),
        }
        .map_err(|error| format!("Sandbox root directory could not be opened: {error}"))
    }

    /// Execute a shell command in the sandbox's working folder (its root unless another was set), confined by the OS
    /// when the sandbox is ([`with_confinement`](Self::with_confinement)); it does not run where that cannot be done.
    /// Otherwise the directory is a working-directory constraint, not an OS filesystem sandbox.
    pub fn execute_process(
        &self,
        command: &str,
        timeout: Duration,
        limits: ProcessLimits,
    ) -> Result<ProcessExecution, String> {
        if command.trim().is_empty() {
            return Err("command must not be empty".into());
        }
        if timeout.is_zero() {
            return Err("timeout must be greater than zero".into());
        }
        if limits.cpu_time_seconds == Some(0) || limits.memory_bytes == Some(0) {
            return Err("process resource limits must be greater than zero when specified".into());
        }

        let sandbox = self.clone();
        let command = command.to_string();
        thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| format!("could not start process runtime: {error}"))?
                .block_on(sandbox.execute_process_async(command, timeout, limits))
        })
        .join()
        .map_err(|_| "shell process worker panicked".to_string())?
    }

    /// Runs `command` in the system's own shell (`/bin/sh`, `cmd.exe`) as a call of this sandbox's job controller
    /// that no session owns, confined as `bash` is. What it leaves running is a background job, which closing the
    /// sandbox ends. Dropping the future stops the command.
    pub async fn execute_process_async(
        &self,
        command: String,
        timeout: Duration,
        limits: ProcessLimits,
    ) -> Result<ProcessExecution, String> {
        if command.trim().is_empty() {
            return Err("command must not be empty".into());
        }
        if timeout.is_zero() {
            return Err("timeout must be greater than zero".into());
        }
        if limits.cpu_time_seconds == Some(0) || limits.memory_bytes == Some(0) {
            return Err("process resource limits must be greater than zero when specified".into());
        }

        let output = self.output_folder()?;
        let mut env: BTreeMap<std::ffi::OsString, std::ffi::OsString> =
            command_environment().collect();
        let mut confinement = None;
        if let Some(settings) = self.confinement_now() {
            let (root, folder) = (self.root_dir.clone(), self.output_dir.clone());
            let own = self.own_folders.clone();
            let mut settings = (*settings).clone();
            settings
                .own_files
                .extend(crate::session_reach::current().own_files);
            // Reads folders, and tries the OS the first time.
            let plan = move || {
                let env = crate::shell::process_environment();
                crate::confine::for_call(&settings, &own, &root, &folder, &env)
            };
            let (planned, set) = tokio::task::spawn_blocking(plan)
                .await
                .map_err(|e| format!("could not plan the confinement: {e}"))??;
            env.extend(set.into_iter().map(|(k, v)| (k.into(), v.into())));
            confinement = Some(planned);
        }
        let isolation_backend = confinement
            .as_ref()
            .and_then(|planned| planned.status().backend)
            .map(str::to_owned);
        let call = format!("execute-{}", uuid::Uuid::new_v4().simple());
        let kept = std::sync::Arc::new(CallOutput([
            output.join(format!("{call}.out")),
            output.join(format!("{call}.err")),
        ]));
        let (shell, option) = system_shell();
        let request = crate::jobs::CallRequest {
            run_id: None,
            owner: None,
            shell_args: vec![option.into(), command.clone().into()],
            verbatim: true,
            env: env.into_iter().collect(),
            timeout: Some(timeout),
            error_path: Some(kept.0[1].clone()),
            keep: Some(kept.clone()),
            // Nothing of a command that ran out of time is shown: it is not given time to end by itself.
            term_grace: Duration::ZERO,
            cpu_seconds: limits.cpu_time_seconds,
            memory_bytes: limits.memory_bytes,
            strict_cpu: limits.strict_cpu,
            strict_memory: limits.strict_memory,
            confinement,
            ..crate::jobs::CallRequest::bash(&call, command, shell, self.working_dir(), &kept.0[0])
        };
        let log = output.join("jobs").join(format!("{call}.log"));
        let jobs = self.default_launcher().controller();
        let outcome = jobs
            .run_call_with_log(request, log)
            .await
            .map_err(|error| error.to_string())?;
        if outcome.timed_out {
            return Ok(ProcessExecution {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: None,
                timed_out: true,
                isolation_backend,
            });
        }
        // The result is the only place the output is given: a part of it is not passed off as all of it.
        let lost = |(code, _): &&(String, String)| code == "output_incomplete";
        if let Some((_, text)) = outcome.warnings.iter().find(lost) {
            return Err(text.clone());
        }
        let read = tokio::task::spawn_blocking(move || {
            let text = |path: &Path| {
                let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
                Ok::<_, String>(String::from_utf8_lossy(&bytes).trim().to_string())
            };
            Ok::<_, String>((text(&kept.0[0])?, text(&kept.0[1])?))
        });
        let (stdout, stderr) = read
            .await
            .map_err(|e| format!("could not read the command's output: {e}"))??;
        Ok(ProcessExecution {
            stdout,
            stderr,
            exit_code: outcome.exit_code.or(outcome.signal.map(|signal| -signal)),
            timed_out: false,
            isolation_backend,
        })
    }

    /// `sandbox.read_file`: lines `offset..offset+limit` of a regular file, numbered from 1. The
    /// file is read line by line only as far as the last line asked for (each line up to
    /// [`GREP_LINE_MAX_BYTES`]), and anything that is not a regular file (a FIFO, a device) is
    /// refused without being opened for a blocking read.
    pub fn read_file(&self, path: &str, offset: usize, limit: usize) -> Result<String, String> {
        let relative = self.rooted_path(path)?;
        let root = self.root_handle()?;
        match root.metadata(&relative) {
            Ok(metadata) if metadata.is_dir() => {
                return Ok(format!("Error: '{}' is a directory, not a file.", path));
            }
            Ok(metadata) if !metadata.is_file() => {
                return Ok(format!("Error: '{}' is not a regular file.", path));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(format!("Error: File '{}' not found.", path));
            }
            Err(e) => return Ok(format!("Error reading file '{}': {}", path, e)),
        }
        let Some(file) = open_regular_in(&root, &relative) else {
            return Ok(format!("Error: '{}' is not a regular file.", path));
        };
        let start = offset.max(1);
        let end = start.saturating_add(limit).saturating_sub(1);
        let mut reader = std::io::BufReader::new(crate::file_tools::InterruptibleReader {
            inner: file,
            interrupt: self.interrupt.clone(),
        });
        let mut line = Vec::new();
        let mut formatted: Vec<String> = Vec::new();
        let mut bytes = 0usize;
        let mut number = 0usize;
        while number < end {
            if bytes >= READ_FILE_MAX_BYTES {
                formatted.push(format!(
                    "[stopped after {bytes} bytes; continue with offset={}]",
                    number + 1
                ));
                break;
            }
            let (more, cut) = match read_capped_line(&mut reader, &mut line, GREP_LINE_MAX_BYTES) {
                Ok(read) => read,
                Err(_) if self.interrupt.is_interrupted() => {
                    self.interrupt.check().map(|()| (false, false))?
                }
                Err(error) => return Ok(format!("Error reading file '{}': {}", path, error)),
            };
            if !more {
                break;
            }
            number += 1;
            if number >= start {
                let mut shown = format!("{}: {}", number, String::from_utf8_lossy(&line));
                if cut {
                    shown.push_str(&format!(
                        " [… line cut: only its first {GREP_LINE_MAX_BYTES} bytes are shown]"
                    ));
                }
                bytes += shown.len() + 1;
                formatted.push(shown);
            }
        }
        if formatted.is_empty() && number > 0 && limit > 0 {
            Ok(format!(
                "Error: offset {start} is past the end of '{path}' ({number} lines)."
            ))
        } else if formatted.is_empty() {
            Ok("(empty file)".to_string())
        } else {
            Ok(formatted.join("\n"))
        }
    }

    pub fn write_file(&self, path: &str, content: &str) -> Result<String, String> {
        let relative = self.rooted_path(path)?;
        let root = self.root_handle()?;
        if let Some(parent) = relative
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            if let Err(e) = root.create_dir_all(parent) {
                return Ok(format!("Error writing file '{}': {}", path, e));
            }
        }
        let _turn = self.turn(path)?;
        let mut options = cap_std::fs::OpenOptions::new();
        options.write(true).create(true);
        let file = match open_regular_with(&root, &relative, options) {
            Ok(Some(file)) => Ok(file),
            Ok(None) => return Ok(format!("Error: '{}' is not a regular file.", path)),
            Err(error) => Err(error),
        };
        match file {
            Ok(mut file) => match file
                .set_len(0)
                .and_then(|()| file.write_all(content.as_bytes()))
            {
                Ok(()) => Ok(format!(
                    "Successfully wrote {} characters to '{}'.",
                    content.chars().count(),
                    path
                )),
                Err(e) => Ok(format!("Error writing file '{}': {}", path, e)),
            },
            Err(e) => Ok(format!("Error writing file '{}': {}", path, e)),
        }
    }

    pub fn edit_file(&self, path: &str, target: &str, replacement: &str) -> Result<String, String> {
        let relative = self.rooted_path(path)?;
        let root = self.root_handle()?;
        let _turn = self.turn(path)?;
        let mut options = cap_std::fs::OpenOptions::new();
        options.read(true).write(true);
        let mut file = match open_regular_with(&root, &relative, options) {
            Ok(Some(file)) => file,
            Ok(None) => return Ok(format!("Error: '{}' is not a regular file.", path)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(format!("Error: File '{}' not found.", path));
            }
            Err(e) => return Ok(format!("Error editing file '{}': {}", path, e)),
        };
        let mut bytes = Vec::new();
        let most = crate::file_tools::EDIT_MAX_BYTES;
        if let Err(e) = (&mut file).take(most + 1).read_to_end(&mut bytes) {
            return Ok(format!("Error editing file '{}': {}", path, e));
        }
        if bytes.len() as u64 > most {
            return Ok(format!(
                "Error: '{path}' is larger than {most} bytes, the most an edit changes."
            ));
        }
        let Ok(c) = String::from_utf8(bytes) else {
            return Ok(format!(
                "Error: '{path}' is not valid UTF-8; edit works on text files."
            ));
        };
        let (updated, done) = match edit_once(path, &c, target, replacement) {
            Ok(edited) => edited,
            Err(refused) => return Ok(refused),
        };
        match file.set_len(0).and_then(|()| {
            use std::io::{Seek, SeekFrom};
            file.seek(SeekFrom::Start(0))?;
            file.write_all(updated.as_bytes())
        }) {
            Ok(()) => Ok(done),
            Err(e) => Ok(format!("Error editing file '{}': {}", path, e)),
        }
    }

    /// The turn to change the file at `path`, which the file tools take too.
    fn turn(&self, path: &str) -> Result<Option<crate::private::Held>, String> {
        let resolved = self.resolve(path)?;
        crate::change_lock::hold(&resolved, || self.interrupt.check())
    }

    pub fn delete(&self, path: &str, recursive: bool) -> Result<String, String> {
        // the file a link leads to stays: only the link goes
        if let Some(done) = self.delete_link(path)? {
            return Ok(done);
        }
        let relative = self.rooted_path(path)?;
        let root = self.root_handle()?;
        if relative == Path::new(".") {
            return Ok("Error: Cannot delete the sandbox root directory.".to_string());
        }
        let holds = |folder: &PathBuf| folder.starts_with(self.root_dir.join(&relative));
        if self.closed_folders().iter().any(holds) {
            return Err(format!(
                "Access denied: '{path}' holds one of ish's own folders."
            ));
        }
        let metadata = match root.symlink_metadata(&relative) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(format!("Error: Path '{}' not found.", path));
            }
            Err(e) => return Ok(format!("Error deleting '{}': {}", path, e)),
        };
        let is_dir = metadata.is_dir();
        let _turn = self.turn(path)?;
        let res = if is_dir {
            if recursive {
                root.remove_dir_all(&relative)
            } else {
                root.remove_dir(&relative)
            }
        } else {
            root.remove_file(&relative)
        };
        match res {
            Ok(_) => Ok(format!(
                "Successfully deleted {} '{}'.",
                if is_dir { "directory" } else { "file" },
                path
            )),
            Err(e) => Ok(format!("Error deleting '{}': {}", path, e)),
        }
    }

    /// When the last component of `path` is a symlink, removes the link itself, as `rm` does:
    /// never its target, and a link to a folder is never followed into a recursive delete. A link
    /// leading outside the workspace (dangling or not) stays refused. `None` when `path` does not
    /// end in a link.
    fn delete_link(&self, path: &str) -> Result<Option<String>, String> {
        let given = Path::new(path);
        let Some(name) = given.file_name() else {
            return Ok(None);
        };
        let parent = given
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| ".".to_string());
        let parent = self.rooted_path(&parent)?;
        let link = if parent == Path::new(".") {
            PathBuf::from(name)
        } else {
            parent.join(name)
        };
        let root = self.root_handle()?;
        match root.symlink_metadata(&link) {
            Ok(meta) if meta.file_type().is_symlink() => {}
            _ => return Ok(None),
        }
        // Where the link leads must lie inside the workspace.
        self.resolve(path)?;
        let removed = root.remove_file(&link);
        // Windows: a link to a folder (a directory symlink or a junction) is removed as a folder
        // entry; this removes the link, not the folder it points to.
        #[cfg(windows)]
        let removed = removed.or_else(|_| root.remove_dir(&link));
        match removed {
            Ok(()) => Ok(Some(format!("Successfully deleted link '{path}'."))),
            Err(e) => Ok(Some(format!("Error deleting '{path}': {e}"))),
        }
    }

    pub fn ls(&self, path: &str) -> Result<String, String> {
        let relative = self.rooted_path(path)?;
        let root = self.root_handle()?;
        match root.read_dir(&relative) {
            Ok(rd) => {
                let mut entries = Vec::new();
                for entry in rd.flatten() {
                    self.interrupt.check()?;
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let is_d = entry.file_type().map(|ty| ty.is_dir()).unwrap_or(false);
                    entries.push(if is_d { format!("{}/", name) } else { name });
                }
                entries.sort();
                if entries.is_empty() {
                    Ok("(empty directory)".to_string())
                } else {
                    Ok(entries.join("\n"))
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(format!("Error: Path '{}' not found.", path))
            }
            Err(e) => Ok(format!("Error listing path '{}': {}", path, e)),
        }
    }

    /// Every entry under `dir`, links not followed; stops early when the call is interrupted
    /// (the caller checks the flag afterwards). ish's own folders and the sandbox's output folder, when they lie
    /// inside the root, are left out with everything in them (stored outputs and job logs are not
    /// workspace content); a walk that starts inside it still lists it.
    fn walk_all(&self, root: &cap_std::fs::Dir, dir: &Path, out: &mut Vec<PathBuf>) {
        self.walk_skipping(root, dir, &self.left_out_of_walks(), out);
    }

    fn walk_skipping(
        &self,
        root: &cap_std::fs::Dir,
        dir: &Path,
        skip: &[PathBuf],
        out: &mut Vec<PathBuf>,
    ) {
        let Ok(rd) = root.read_dir(dir) else {
            return;
        };
        for entry in rd.flatten() {
            if self.interrupt.is_interrupted() {
                return;
            }
            let name = entry.file_name();
            let relative = if dir == Path::new(".") {
                PathBuf::from(name)
            } else {
                dir.join(name)
            };
            if skip.contains(&relative) {
                continue;
            }
            out.push(relative.clone());
            if entry.file_type().map(|ty| ty.is_dir()).unwrap_or(false) {
                self.walk_skipping(root, &relative, skip, out);
            }
        }
    }

    /// The files under `dir` a folder search reads: links not followed, the output folder, ish's own folders,
    /// version-control folders and (from `/`) `/proc`, `/sys` and `/dev` left out, and no more
    /// than the file limit (one more is collected so that reaching it is noticed) or the time.
    fn walk_search(&self, walk: &mut SearchWalk<'_>, dir: &Path, top: bool) {
        let Ok(rd) = walk.root.read_dir(dir) else {
            return;
        };
        for entry in rd.flatten() {
            if self.interrupt.is_interrupted() || walk.stopped.is_some() {
                return;
            }
            if walk.files.len() > walk.limits.max_files {
                *walk.stopped = Some(format!("after {} files", walk.limits.max_files));
                return;
            }
            if walk.started.elapsed() >= walk.limits.max_time {
                *walk.stopped = Some(format!("after {} s", walk.limits.max_time.as_secs_f64()));
                return;
            }
            let name = entry.file_name();
            let relative = if dir == Path::new(".") {
                PathBuf::from(&name)
            } else {
                dir.join(&name)
            };
            if walk.left_out.contains(&relative) {
                continue;
            }
            let is_dir = entry.file_type().map(|ty| ty.is_dir()).unwrap_or(false);
            if is_dir {
                let skipped = matches!(name.to_str(), Some(".git" | ".hg" | ".svn"))
                    || (top
                        && walk.skip_system
                        && matches!(name.to_str(), Some("proc" | "sys" | "dev")));
                if skipped {
                    walk.skipped.folders.push(virtual_path(&relative));
                    continue;
                }
                self.walk_search(walk, &relative, false);
            } else {
                walk.files.push(relative);
            }
        }
    }

    pub fn glob(&self, pattern: &str, path: &str) -> Result<String, String> {
        let glob = GlobPattern::new(pattern)?;
        let t = self.rooted_path(path)?;
        let root = self.root_handle()?;
        if !root.metadata(&t).map(|m| m.is_dir()).unwrap_or(false) {
            return Ok(format!(
                "Error: Path '{}' not found or is not a directory.",
                path
            ));
        }
        let mut candidates = Vec::new();
        let recursive = pattern.contains("**") || pattern.contains('/');
        if recursive {
            self.walk_all(&root, &t, &mut candidates);
            self.interrupt.check()?;
        } else if let Ok(rd) = root.read_dir(&t) {
            for e in rd.flatten() {
                self.interrupt.check()?;
                let name = e.file_name();
                candidates.push(if t == Path::new(".") {
                    PathBuf::from(name)
                } else {
                    t.join(name)
                });
            }
        }
        let mut matched = Vec::new();
        for c in candidates {
            self.interrupt.check()?;
            let rel_to_t = virtual_path(c.strip_prefix(&t).unwrap_or(&c));
            if glob.matches(&rel_to_t) {
                matched.push(virtual_path(&c));
            }
        }
        matched.sort();
        if matched.is_empty() {
            Ok("(no matches found)".to_string())
        } else {
            Ok(matched.join("\n"))
        }
    }

    /// Whether `path` is one of [`Self::own_files`] or in one, also by a link.
    pub(crate) fn is_own_file(&self, path: &Path) -> bool {
        if self.own_files.is_empty() {
            return false;
        }
        let path = ish_data_plane::paths::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.own_files
            .iter()
            .any(|own| crate::workspace::lies_in_own(&path, own))
    }

    pub fn grep(&self, query: &str, path: &str, case_sensitive: bool) -> Result<String, String> {
        self.grep_within(query, path, case_sensitive, GrepLimits::DEFAULT)
    }

    /// [`grep`](Self::grep) with its cost limits. A file the caller names is always searched
    /// (dotfiles too); a folder search leaves out version-control folders (`.git`, `.hg`, `.svn`),
    /// binary files (a NUL byte in the first 64 KiB) and, from `/`, `/proc`, `/sys` and `/dev`, and
    /// stops at the first limit reached. The result ends with a line saying what was left out and
    /// where the search stopped.
    pub(crate) fn grep_within(
        &self,
        query: &str,
        path: &str,
        case_sensitive: bool,
        limits: GrepLimits,
    ) -> Result<String, String> {
        let started = std::time::Instant::now();
        let relative = self.rooted_path(path)?;
        let root = self.root_handle()?;
        let pat = if case_sensitive {
            query.to_string()
        } else {
            format!("(?i){}", query)
        };
        let re = match Regex::new(&pat) {
            Ok(r) => r,
            Err(e) => return Ok(format!("Error running grep for '{}': {}", query, e)),
        };
        let mut files = Vec::new();
        let named_file = root
            .metadata(&relative)
            .map(|m| m.is_file())
            .unwrap_or(false);
        let mut skipped = GrepSkipped::default();
        let mut stopped: Option<String> = None;
        if named_file {
            files.push(relative.clone());
        } else {
            let folder = virtual_path(&relative);
            let skip_system =
                self.root_dir.parent().is_none() && (folder == "." || folder.is_empty());
            let left_out = self.left_out_of_walks();
            let mut walk = SearchWalk {
                root: &root,
                left_out: &left_out,
                skip_system,
                limits,
                started,
                files: &mut files,
                skipped: &mut skipped,
                stopped: &mut stopped,
            };
            self.walk_search(&mut walk, &relative, true);
            self.interrupt.check()?;
        }
        files.sort();
        let mut matches = Vec::new();
        let mut line = Vec::new();
        let mut files_read = 0usize;
        let mut bytes_read = 0u64;
        let mut cut_at = None;
        'files: for file_path in files {
            self.interrupt.check()?;
            let fname = file_path
                .file_name()
                .map(|n| n.to_string_lossy())
                .unwrap_or_default();
            if cfg!(windows) && crate::file_tools::windows_device_name(&fname).is_some() {
                continue;
            }
            if self.is_own_file(&self.root_dir.join(&file_path)) {
                skipped.own += 1;
                continue;
            }
            let Some(file) = open_regular_in(&root, &file_path) else {
                continue;
            };
            if files_read >= limits.max_files {
                stopped = Some(format!("after {} files", limits.max_files));
                break;
            }
            if started.elapsed() >= limits.max_time {
                stopped = Some(format!("after {} s", limits.max_time.as_secs_f64()));
                break;
            }
            let size = file.metadata().map(|m| m.len()).unwrap_or(0);
            let budget = limits.max_bytes.saturating_sub(bytes_read);
            if budget == 0 {
                stopped = Some(format!("after {} bytes", limits.max_bytes));
                break;
            }
            files_read += 1;
            // Streamed line by line through a bounded buffer: at most GREP_LINE_MAX_BYTES of a
            // line are kept, searched and shown; the rest of a longer line is skipped.
            let mut reader = std::io::BufReader::with_capacity(
                64 * 1024,
                crate::file_tools::InterruptibleReader {
                    // A file can grow, or report no size (`/proc`), while it is read.
                    inner: file.take(budget),
                    interrupt: self.interrupt.clone(),
                },
            );
            match std::io::BufRead::fill_buf(&mut reader) {
                Ok(head) if head.contains(&0) => {
                    skipped.binary += 1;
                    continue;
                }
                // The other files may still fit; a file the caller names is searched as far as it goes.
                Ok(_) if size > budget && !named_file => {
                    skipped.large += 1;
                    continue;
                }
                Ok(_) => {}
                Err(_) => {
                    self.interrupt.check()?;
                    continue;
                }
            }
            let mut number = 0usize;
            loop {
                let (more, cut) =
                    match read_capped_line(&mut reader, &mut line, GREP_LINE_MAX_BYTES) {
                        Ok(read) => read,
                        Err(_) => {
                            self.interrupt.check()?;
                            break;
                        }
                    };
                if !more {
                    break;
                }
                number += 1;
                if number.is_multiple_of(1024) && started.elapsed() >= limits.max_time {
                    stopped = Some(format!("after {} s", limits.max_time.as_secs_f64()));
                    break 'files;
                }
                let text = String::from_utf8_lossy(&line);
                if re.is_match(&text) {
                    let mut shown =
                        format!("{}:{}: {}", virtual_path(&file_path), number, text.trim());
                    if cut {
                        shown.push_str(&format!(
                            " [… line cut: only its first {GREP_LINE_MAX_BYTES} bytes are searched and shown]"
                        ));
                    }
                    matches.push(shown);
                    if matches.len() >= 100 {
                        matches.push("... (truncated at 100 matches)".to_string());
                        if let Some(note) = skipped.note(named_file) {
                            matches.push(note);
                        }
                        return Ok(matches.join("\n"));
                    }
                }
            }
            let unread = reader.get_ref().inner.limit();
            bytes_read += budget - unread;
            if unread == 0 && size != budget {
                stopped = Some(format!("after {} bytes", limits.max_bytes));
                if named_file {
                    cut_at = Some(number);
                }
                break;
            }
        }
        if matches.is_empty() {
            matches.push("(no matches found)".to_string());
        }
        if let Some(note) = skipped.note(named_file) {
            matches.push(note);
        }
        if let Some((stopped, line)) = stopped.as_ref().zip(cut_at) {
            matches.push(format!(
                "[search stopped {stopped}, in line {line}: the rest of the file was not searched; use `bash` to search it in parts]"
            ));
        } else if let Some(stopped) = stopped {
            matches.push(format!(
                "[search stopped {stopped}: files after that were not searched; narrow `path` or `pattern`]"
            ));
        }
        Ok(matches.join("\n"))
    }
}

/// `text` of the file `path` with `target`, which must occur once, replaced: the new text and what to say when it is
/// written, or why nothing is replaced. Without an exact match, one that ignores the space around lines counts.
pub(crate) fn edit_once(
    path: &str,
    text: &str,
    target: &str,
    replacement: &str,
) -> Result<(String, String), String> {
    let count = text.matches(target).count();
    if count == 1 {
        return Ok((
            text.replacen(target, replacement, 1),
            format!("Successfully edited '{path}'."),
        ));
    }
    if count > 1 {
        return Err(format!(
            "Error: Target content occurs {count} times in '{path}'. Must be unique."
        ));
    }

    // Whitespace-tolerant line-by-line fallback
    let cl: Vec<&str> = text.split_inclusive('\n').collect();
    let tl: Vec<&str> = target.split_inclusive('\n').collect();
    let trimmed = |lines: &[&str]| -> Vec<String> {
        lines
            .iter()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect()
    };
    let st = trimmed(&tl);
    if !st.is_empty() && cl.len() >= tl.len() {
        let matches: Vec<usize> = (0..=(cl.len() - tl.len()))
            .filter(|i| trimmed(&cl[*i..i + tl.len()]) == st)
            .collect();
        if let [idx] = matches[..] {
            let mut out = cl[..idx].concat();
            out.push_str(replacement);
            if !replacement.is_empty() && !replacement.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&cl[idx + tl.len()..].concat());
            return Ok((
                out,
                format!("Successfully edited '{path}' (matched with whitespace tolerance)."),
            ));
        } else if matches.len() > 1 {
            return Err(format!(
                "Error: Target content matches {} locations in '{path}'.",
                matches.len()
            ));
        }
    }
    Err(format!("Error: Target content not found in '{path}'."))
}

/// The cost limits of one `grep` call: files opened, bytes read and time taken.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GrepLimits {
    pub(crate) max_files: usize,
    pub(crate) max_bytes: u64,
    pub(crate) max_time: Duration,
}

impl GrepLimits {
    /// 20,000 files, 256 MiB, 30 seconds.
    pub(crate) const DEFAULT: GrepLimits = GrepLimits {
        max_files: 20_000,
        max_bytes: 256 * 1024 * 1024,
        max_time: Duration::from_secs(30),
    };
}

/// The state of a `grep` folder walk.
struct SearchWalk<'a> {
    root: &'a cap_std::fs::Dir,
    left_out: &'a [PathBuf],
    skip_system: bool,
    limits: GrepLimits,
    started: std::time::Instant,
    files: &'a mut Vec<PathBuf>,
    skipped: &'a mut GrepSkipped,
    stopped: &'a mut Option<String>,
}

/// What a `grep` folder search left out.
#[derive(Default)]
pub(crate) struct GrepSkipped {
    pub(crate) folders: Vec<String>,
    pub(crate) binary: usize,
    /// ish's own files.
    pub(crate) own: usize,
    /// Files larger than what was left of the byte limit.
    pub(crate) large: usize,
}

impl GrepSkipped {
    pub(crate) fn note(&self, named_file: bool) -> Option<String> {
        if named_file && self.own > 0 {
            return Some("[not searched: a file of ish's own]".to_string());
        }
        if named_file {
            return (self.binary > 0).then(|| "[not searched: a binary file]".to_string());
        }
        let mut parts = Vec::new();
        if self.binary > 0 {
            parts.push(format!(
                "{} binary file{}",
                self.binary,
                if self.binary == 1 { "" } else { "s" }
            ));
        }
        if self.own > 0 {
            parts.push("ish's own files".to_string());
        }
        if self.large > 0 {
            parts.push(format!(
                "{} file{} too large for what is left of the search's byte limit (name one in `path` to search it)",
                self.large,
                if self.large == 1 { "" } else { "s" }
            ));
        }
        if !self.folders.is_empty() {
            let mut folders = self.folders.clone();
            folders.sort();
            let shown = folders
                .iter()
                .take(5)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            let more = folders.len().saturating_sub(5);
            parts.push(if more > 0 {
                format!("the folders {shown} and {more} more")
            } else {
                format!(
                    "the folder{} {shown}",
                    if folders.len() == 1 { "" } else { "s" }
                )
            });
        }
        (!parts.is_empty()).then(|| format!("[not searched: {}]", parts.join(", ")))
    }
}

/// A glob pattern, read once for all the paths it is compared with: `*` and `?` match within one
/// path segment, `**` (a whole segment) matches any number of segments, `[abc]`, `[a-z]` and
/// `[!a]` match one character of a class, and `{a,b}` matches either alternative (nested braces
/// too). An unclosed `[` or `{` is an ordinary character.
pub(crate) struct GlobPattern {
    /// Each combination of the `{…,…}` alternatives, as its path segments.
    combinations: Vec<Vec<String>>,
}

impl GlobPattern {
    const MAX_CHARS: usize = 1024;
    const MAX_NESTING: usize = 8;
    const MAX_COMBINATIONS: usize = 256;

    /// Refuses a pattern that would cost more than these limits before doing its work.
    pub(crate) fn new(pattern: &str) -> Result<GlobPattern, String> {
        let chars: Vec<char> = pattern.chars().collect();
        if chars.len() > Self::MAX_CHARS {
            return Err(format!(
                "The glob pattern has {} characters; the most is {}. Use a shorter pattern.",
                chars.len(),
                Self::MAX_CHARS
            ));
        }
        // The `}` that closes each `{`, for the braces that are closed.
        let mut closes = vec![None; chars.len()];
        let mut open = Vec::new();
        for (index, ch) in chars.iter().enumerate() {
            match ch {
                '{' => open.push(index),
                '}' => {
                    if let Some(at) = open.pop() {
                        closes[at] = Some(index);
                    }
                }
                _ => {}
            }
        }
        let combinations = Self::expand(&chars, &closes, 0..chars.len(), 0)?
            .into_iter()
            .map(|pattern| {
                let mut segments: Vec<String> = Vec::new();
                for segment in pattern.split('/').filter(|part| !part.is_empty()) {
                    // `**/**` matches what `**` does.
                    if segment != "**" || segments.last().map(String::as_str) != Some("**") {
                        segments.push(segment.to_string());
                    }
                }
                segments
            })
            .collect();
        Ok(GlobPattern { combinations })
    }

    /// The combinations of `chars[range]`; stops with an error as soon as there are too many.
    fn expand(
        chars: &[char],
        closes: &[Option<usize>],
        range: std::ops::Range<usize>,
        nesting: usize,
    ) -> Result<Vec<String>, String> {
        if nesting > Self::MAX_NESTING {
            return Err(format!(
                "The glob pattern nests more than {} levels of braces. Use a simpler pattern.",
                Self::MAX_NESTING
            ));
        }
        let mut built = vec![String::new()];
        let mut at = range.start;
        while at < range.end {
            let group = closes[at].map(|close| (close, Self::choices(chars, closes, at, close)));
            // Braces without a comma are ordinary characters.
            let Some((close, choices)) = group.filter(|(_, choices)| choices.len() > 1) else {
                built.iter_mut().for_each(|text| text.push(chars[at]));
                at += 1;
                continue;
            };
            let mut next = Vec::new();
            for choice in choices {
                for tail in Self::expand(chars, closes, choice, nesting + 1)? {
                    if next.len() + built.len() > Self::MAX_COMBINATIONS {
                        return Err(format!(
                            "The glob pattern's braces have more than {} combinations. Use fewer `{{…}}` groups, or several calls.",
                            Self::MAX_COMBINATIONS
                        ));
                    }
                    next.extend(built.iter().map(|head| format!("{head}{tail}")));
                }
            }
            built = next;
            at = close + 1;
        }
        Ok(built)
    }

    /// The ranges between the commas of the group `chars[open..=close]`, nested groups skipped.
    fn choices(
        chars: &[char],
        closes: &[Option<usize>],
        open: usize,
        close: usize,
    ) -> Vec<std::ops::Range<usize>> {
        let (mut choices, mut start, mut at) = (Vec::new(), open + 1, open + 1);
        while at < close {
            if let Some(inner) = closes[at] {
                at = inner;
            } else if chars[at] == ',' {
                choices.push(start..at);
                start = at + 1;
            }
            at += 1;
        }
        choices.push(start..close);
        choices
    }

    /// Whether the `/`-separated `path` matches.
    pub(crate) fn matches(&self, path: &str) -> bool {
        let path: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
        self.combinations
            .iter()
            .any(|pattern| match_segments(pattern, &path))
    }
}

/// Only the last `**` passed is ever taken back, so the work is at most the product of the lengths.
fn match_segments(pattern: &[String], path: &[&str]) -> bool {
    let (mut at, mut name) = (0, 0);
    let mut stars: Option<(usize, usize)> = None;
    while name < path.len() {
        if pattern.get(at).is_some_and(|segment| segment == "**") {
            at += 1;
            stars = Some((at, name));
        } else if pattern
            .get(at)
            .is_some_and(|segment| match_segment(segment, path[name]))
        {
            at += 1;
            name += 1;
        } else if let Some((after, taken)) = stars {
            at = after;
            name = taken + 1;
            stars = Some((after, name));
        } else {
            return false;
        }
    }
    pattern[at..].iter().all(|segment| segment == "**")
}

/// `*`, `?` and `[…]` within one path segment.
fn match_segment(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = name.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut star_t) = (None, 0usize);
    while ti < t.len() {
        let step = if pi < p.len() {
            match p[pi] {
                '*' => {
                    star = Some(pi);
                    star_t = ti;
                    pi += 1;
                    continue;
                }
                '?' => Some(pi + 1),
                '[' => match class_match(&p, pi, t[ti]) {
                    Some((true, next)) => Some(next),
                    Some((false, _)) => None,
                    None if t[ti] == '[' => Some(pi + 1),
                    None => None,
                },
                ch if ch == t[ti] => Some(pi + 1),
                _ => None,
            }
        } else {
            None
        };
        match step {
            Some(next) => {
                pi = next;
                ti += 1;
            }
            None => match star {
                Some(at) => {
                    pi = at + 1;
                    star_t += 1;
                    ti = star_t;
                }
                None => return false,
            },
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

/// Whether `ch` is in the class starting at `p[open]` (`[`), and the index after the class;
/// `None` when the class is not closed.
fn class_match(p: &[char], open: usize, ch: char) -> Option<(bool, usize)> {
    let mut i = open + 1;
    let negate = matches!(p.get(i), Some('!' | '^'));
    if negate {
        i += 1;
    }
    let mut found = false;
    let mut first = true;
    while i < p.len() {
        if p[i] == ']' && !first {
            return Some((found != negate, i + 1));
        }
        first = false;
        if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
            if p[i] <= ch && ch <= p[i + 2] {
                found = true;
            }
            i += 3;
        } else {
            if p[i] == ch {
                found = true;
            }
            i += 1;
        }
    }
    None
}

/// Bytes of one line `grep` keeps, searches and shows; the rest of a longer line (a minified
/// file, a binary file without newlines) is read past without being kept.
pub const GREP_LINE_MAX_BYTES: usize = 64 * 1024;

/// Opens `relative` under `root` for reading only when it is a regular file at open time. On
/// Unix the open does not block, so a FIFO put in place after the folder was listed is skipped
/// instead of stalling the search.
#[doc(hidden)]
pub fn open_regular_in(root: &cap_std::fs::Dir, relative: &Path) -> Option<std::fs::File> {
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true);
    open_regular_with(root, relative, options).ok()?
}

/// Opens `relative` with `options` without waiting for the other end of a FIFO; `None` when it is
/// not a regular file.
fn open_regular_with(
    root: &cap_std::fs::Dir,
    relative: &Path,
    #[cfg_attr(not(unix), allow(unused_mut))] mut options: cap_std::fs::OpenOptions,
) -> std::io::Result<Option<std::fs::File>> {
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    match root.open_with(relative, &options) {
        Ok(file) => {
            let file = file.into_std();
            Ok(file.metadata()?.is_file().then_some(file))
        }
        // A FIFO nobody reads, opened to write.
        #[cfg(unix)]
        Err(error) if error.raw_os_error() == Some(libc::ENXIO) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Text `sandbox.read_file` returns at most, whatever `limit` asks for.
const READ_FILE_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Reads the next line of `reader` into `line` (without its `\n`, and without the `\r` of a
/// `\r\n`), keeping at most `cap` bytes and reading past the rest. Returns (a line was read,
/// the line was cut).
pub(crate) fn read_capped_line(
    reader: &mut impl std::io::BufRead,
    line: &mut Vec<u8>,
    cap: usize,
) -> std::io::Result<(bool, bool)> {
    line.clear();
    let (mut any, mut cut) = (false, false);
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok((any, cut));
        }
        any = true;
        let (take, found) = match buf.iter().position(|b| *b == b'\n') {
            Some(i) => (i, true),
            None => (buf.len(), false),
        };
        let room = cap.saturating_sub(line.len());
        if take > room {
            cut = true;
        }
        line.extend_from_slice(&buf[..take.min(room)]);
        reader.consume(if found { take + 1 } else { take });
        if found {
            if !cut && line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok((true, cut));
        }
    }
}

/// Symlinks followed while resolving one path before giving up (the usual kernel limit).
const MAX_LINK_HOPS: usize = 40;

/// The `\\server\share` (or `\\?`, `\\.`) prefix of a Windows path that starts with two
/// separators, when the workspace `root` is not on that same share; `None` for any other path.
/// Lexical only: nothing is opened. A verbatim `\\?\UNC\server\share` names the share as
/// `\\server\share`.
pub(crate) fn network_or_device_path(path: &str, root: &Path) -> Option<String> {
    let normalized = path.replace('/', "\\");
    // `\??\…` is passed to the system as a native path, a share or device included.
    if normalized.starts_with("\\??\\") {
        return Some("\\??".to_string());
    }
    let rest = normalized.strip_prefix("\\\\")?;
    let share = |rest: &str| -> String {
        let rest = rest
            .strip_prefix("?\\UNC\\")
            .or_else(|| rest.strip_prefix("?\\unc\\"))
            .unwrap_or(rest);
        let mut parts = rest.split('\\').filter(|part| !part.is_empty());
        let server = parts.next().unwrap_or("");
        let name = parts.next().unwrap_or("");
        format!("\\\\{server}\\{name}").to_lowercase()
    };
    let prefix = share(rest);
    let root = root.to_string_lossy().replace('/', "\\");
    let root_share = root.strip_prefix("\\\\").map(share);
    // `\\?\C:\…` and `\\.\…` are a verbatim or device path, never the workspace's share.
    let device = rest.starts_with("?\\") && !rest.to_lowercase().starts_with("?\\unc\\")
        || rest.starts_with(".\\")
        || rest == "?"
        || rest == ".";
    if !device && root_share.as_deref() == Some(prefix.as_str()) {
        return None;
    }
    Some(prefix)
}

/// Where `path` (absolute) leads when it does not fully exist: walks it component by component,
/// following every symlink, dangling ones and the last component included, and applies `..` to
/// the real folder reached so far. From the first component that does not exist, the rest is
/// appended as named (with `..` removing the previous name). A link loop stops the walk; the
/// rest is appended as named, and opening the result then fails.
pub(crate) fn resolve_through_links(path: &Path) -> PathBuf {
    let resolved = walk_links(path, &mut |_, _| true);
    // The folders that exist are spelled as the file system spells them (on a file system that
    // ignores case, `resolved` may hold a name written in another case), so the result compares
    // with a canonical workspace path; the names that do not exist yet follow as written.
    let mut head = resolved.clone();
    let mut tail = Vec::new();
    loop {
        if let Ok(canonical) = ish_data_plane::paths::canonicalize(&head) {
            let mut out = canonical;
            for name in tail.iter().rev() {
                out.push(name);
            }
            return out;
        }
        match (
            head.file_name().map(|name| name.to_os_string()),
            head.parent(),
        ) {
            (Some(name), Some(parent)) => {
                tail.push(name);
                head = parent.to_path_buf();
            }
            _ => return resolved,
        }
    }
}

/// The network or device path ([`network_or_device_path`]) a link on the way of `path` leads to.
/// Only the text of the links is read: a link to such a place is not followed.
pub(crate) fn link_to_network_path(path: &Path, root: &Path) -> Option<String> {
    let mut found = None;
    walk_links(path, &mut |_, target| {
        let text = target.to_string_lossy().replace('/', "\\");
        // `\\?\C:\…`, how Windows stores some links, is an ordinary folder of a drive.
        let drive = text
            .strip_prefix(r"\\?\")
            .is_some_and(|rest| rest.as_bytes().get(1) == Some(&b':'));
        if !drive {
            found = network_or_device_path(&text, root);
        }
        found.is_none()
    });
    found
}

/// The walk of [`resolve_through_links`]. `follow` gets each link with its target and says whether
/// to go on; when it says no, the walk ends there.
pub(crate) fn walk_links(path: &Path, follow: &mut dyn FnMut(&Path, &Path) -> bool) -> PathBuf {
    enum Part {
        Root(PathBuf),
        Parent,
        Name(std::ffi::OsString),
    }
    fn parts(path: &Path) -> Vec<Part> {
        let mut parts = Vec::new();
        let mut root = PathBuf::new();
        for component in path.components() {
            match component {
                Component::Prefix(_) | Component::RootDir => {
                    root.push(component.as_os_str());
                    continue;
                }
                _ => {}
            }
            if !root.as_os_str().is_empty() {
                parts.push(Part::Root(std::mem::take(&mut root)));
            }
            match component {
                Component::ParentDir => parts.push(Part::Parent),
                Component::Normal(name) => parts.push(Part::Name(name.to_os_string())),
                _ => {}
            }
        }
        if !root.as_os_str().is_empty() {
            parts.push(Part::Root(root));
        }
        parts
    }

    let mut pending = parts(path);
    pending.reverse();
    let mut resolved = PathBuf::new();
    let mut hops = 0usize;
    let mut walking = true;
    while let Some(part) = pending.pop() {
        match part {
            Part::Root(root) => resolved = root,
            Part::Parent => {
                resolved.pop();
            }
            Part::Name(name) => {
                let candidate = resolved.join(&name);
                if !walking {
                    resolved = candidate;
                    continue;
                }
                match fs::symlink_metadata(&candidate) {
                    Ok(meta) if meta.file_type().is_symlink() && hops < MAX_LINK_HOPS => {
                        hops += 1;
                        match fs::read_link(&candidate) {
                            Ok(target) => {
                                let target =
                                    ish_data_plane::paths::simplify_windows_verbatim_path(target);
                                if !follow(&candidate, &target) {
                                    return candidate;
                                }
                                // A relative target continues from the link's folder (`resolved`).
                                let mut next = parts(&target);
                                next.reverse();
                                pending.extend(next);
                            }
                            Err(_) => {
                                resolved = candidate;
                                walking = false;
                            }
                        }
                    }
                    Ok(meta) if !meta.file_type().is_symlink() => resolved = candidate,
                    _ => {
                        resolved = candidate;
                        walking = false;
                    }
                }
            }
        }
    }
    resolved
}

/// Renders a path relative to the sandbox root in the sandbox's virtual form: components joined
/// with `/` on every platform, so tool results and glob patterns do not depend on the host OS.
fn virtual_path(path: &Path) -> String {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// The files a call of [`LocalSandbox::execute_process_async`] writes; they go once the result has been read.
#[derive(Debug)]
struct CallOutput([PathBuf; 2]);

impl Drop for CallOutput {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

/// The system's own shell and the option its command follows. `cmd.exe` takes the command as it is, as `sh -c`
/// does: quoted, its inner quotes would be written `\"`, which it does not understand.
fn system_shell() -> (PathBuf, &'static str) {
    if cfg!(windows) {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        (Path::new(&root).join("System32").join("cmd.exe"), "/C")
    } else {
        ("/bin/sh".into(), "-c")
    }
}

/// Installs tokio's SIGCHLD handler (it reaps child processes through signal-hook-registry, which sets
/// no `SA_ONSTACK`) before the first child is spawned, then adds `SA_ONSTACK` to it. A host runtime
/// that only runs signal handlers on an alternate signal stack (Go aborts the process with "non-Go
/// code set up signal handler without SA_ONSTACK flag") then survives a child exiting while one of
/// its threads takes the signal. Call it inside the tokio runtime, before every spawn.
#[cfg(unix)]
pub(crate) fn prepare_child_signal() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static PREPARED: AtomicBool = AtomicBool::new(false);
    if PREPARED.load(Ordering::Acquire) {
        return;
    }
    let Ok(_registered) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())
    else {
        return;
    };
    // SAFETY: reads and rewrites the process's SIGCHLD disposition with the same handler and mask,
    // only adding SA_ONSTACK; the sigaction structs are fully initialized by the first call.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut action) == 0
            && action.sa_sigaction != libc::SIG_DFL
            && action.sa_sigaction != libc::SIG_IGN
        {
            action.sa_flags |= libc::SA_ONSTACK;
            if libc::sigaction(libc::SIGCHLD, &action, std::ptr::null_mut()) == 0 {
                PREPARED.store(true, Ordering::Release);
            }
        }
    }
}

/// No SIGCHLD handler to prepare off Unix.
#[cfg(not(unix))]
pub(crate) fn prepare_child_signal() {}

/// What a command of [`LocalSandbox::execute_process_async`] gets of this process's environment: the ordinary
/// process-discovery, locale and temporary-directory settings, and nothing else, so no credentials.
fn command_environment() -> impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)> {
    [
        "PATH",
        "PATHEXT",
        // Runtime roots are installation paths, not credentials. Some managed
        // runtimes (notably dotnet on macOS runners) need them after env_clear.
        "DOTNET_ROOT",
        "DOTNET_ROOT_X64",
        "DOTNET_ROOT_ARM64",
        "SystemRoot",
        "WINDIR",
        "TEMP",
        "TMP",
        "TMPDIR",
        "LANG",
        "LC_ALL",
        "TERM",
    ]
    .into_iter()
    .filter_map(|key| Some((key.into(), std::env::var_os(key)?)))
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn sandbox_profile_escape(value: &str) -> Result<String, String> {
    if value.contains(['\n', '\r', '\0']) {
        return Err("sandbox root path contains a control character".into());
    }
    Ok(value.replace('\\', "\\\\").replace('"', "\\\""))
}

#[cfg(all(unix, any(test, ish_test_hooks)))]
pub(crate) fn configure_process_limits(
    process: &mut std::process::Command,
    limits: ProcessLimits,
) -> Result<(), String> {
    configure_process_limits_where(!cfg!(target_os = "macos"), process, limits)
}

/// [`configure_process_limits`] on an OS that can (`memory_enforced`) or cannot hold a process to a memory
/// limit: the one rule of the `bash` tool (`jobs::memory_limit_where`). For the tests-only launcher.
#[cfg(all(unix, any(test, ish_test_hooks)))]
fn configure_process_limits_where(
    memory_enforced: bool,
    process: &mut std::process::Command,
    mut limits: ProcessLimits,
) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    if !memory_enforced {
        limits.memory_bytes =
            crate::jobs::memory_limit_where(false, limits.memory_bytes, limits.strict_memory)
                .map_err(|e| e.to_string())?
                .apply;
    }
    if limits.cpu_time_seconds.is_none() && limits.memory_bytes.is_none() {
        return Ok(());
    }
    unsafe {
        process.pre_exec(move || {
            if let Some(seconds) = limits.cpu_time_seconds {
                let soft = libc::rlim_t::try_from(seconds).map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, "CPU limit is too large")
                })?;
                let hard = libc::rlim_t::try_from(seconds.saturating_add(5)).map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, "CPU limit is too large")
                })?;
                let limit = libc::rlimit {
                    rlim_cur: soft,
                    rlim_max: hard,
                };
                if libc::setrlimit(libc::RLIMIT_CPU, &limit) != 0 && limits.strict_cpu {
                    return Err(std::io::Error::last_os_error());
                }
            }
            if let Some(bytes) = limits.memory_bytes {
                let value = libc::rlim_t::try_from(bytes).map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "memory limit is too large",
                    )
                })?;
                let limit = libc::rlimit {
                    rlim_cur: value,
                    rlim_max: value,
                };
                if libc::setrlimit(libc::RLIMIT_AS, &limit) != 0 && limits.strict_memory {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    Ok(())
}

#[cfg(test)]
mod profile_tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn the_child_signal_handler_runs_on_the_alternate_stack() {
        prepare_child_signal();
        // SAFETY: reads the SIGCHLD disposition into a zeroed struct.
        let flags = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            assert_eq!(
                libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut action),
                0
            );
            action.sa_flags
        };
        assert_ne!(
            flags & libc::SA_ONSTACK,
            0,
            "tokio's SIGCHLD handler lacks SA_ONSTACK"
        );
    }

    fn temporary_root() -> PathBuf {
        let root = std::env::temp_dir().join(format!("ish-process-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[tokio::test]
    async fn shell_process_does_not_inherit_application_credentials() {
        // Set by cargo for this process, as an application's own variables are for it.
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        #[cfg(unix)]
        let command = "test -z \"${CARGO_MANIFEST_DIR+x}\" && test -n \"$PATH\"";
        #[cfg(windows)]
        let command = "if defined CARGO_MANIFEST_DIR exit /b 1";
        let root = temporary_root();
        let sandbox = LocalSandbox::new(&root.to_string_lossy());
        let limit = Duration::from_secs(60);
        let result = sandbox
            .execute_process_async(command.into(), limit, ProcessLimits::default())
            .await
            .unwrap();
        assert_eq!(result.exit_code, Some(0));
        assert!(result.stdout.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    /// Both streams come back whole and apart, under the supervisor and without one, and what a process left
    /// running writes later is in neither.
    #[cfg(unix)]
    #[tokio::test]
    async fn execute_keeps_the_two_streams_apart() {
        for without_supervisor in [false, true] {
            let root = temporary_root();
            let folder = root.join("out/jobs");
            let mut cfg = crate::jobs::JobsConfig::new(&folder, false);
            cfg.cache_dir = Some(root.join("cache"));
            cfg.test_hooks.supervisor_unavailable = without_supervisor;
            let jobs = crate::jobs::JobController::new(cfg);
            let sandbox =
                LocalSandbox::new(&root.to_string_lossy()).with_job_controller(jobs.clone());
            let command = "(sleep 1; echo late; echo late >&2; sleep 300) &
                i=0; while [ $i -lt 9000 ]; do echo out-$i; echo err-$i >&2; i=$((i+1)); done; exit 3";
            let result = sandbox
                .execute_process_async(command.into(), Duration::from_secs(60), Default::default())
                .await
                .unwrap();
            let lines = |stream: &str| {
                let lines: Vec<String> = (0..9000).map(|i| format!("{stream}-{i}")).collect();
                lines.join("\n")
            };
            assert!(result.stdout == lines("out"), "stdout is not whole");
            assert!(result.stderr == lines("err"), "stderr is not whole");
            assert_eq!(result.exit_code, Some(3));
            assert_eq!(jobs.jobs().await.len(), 1);
            // The files the output went through are gone.
            let kept = fs::read_dir(&sandbox.output_dir).unwrap().flatten();
            let kept: Vec<_> = kept.map(|e| e.file_name()).collect();
            assert!(
                !kept
                    .iter()
                    .any(|name| name.to_string_lossy().starts_with("execute-")),
                "{kept:?}"
            );
            assert!(jobs.end_unowned().await.is_empty());
            let left = jobs.jobs_now();
            assert!(
                left.iter()
                    .all(|j| j.state == crate::jobs::JobState::Exited),
                "{left:?}"
            );
            fs::remove_dir_all(root).unwrap();
        }
    }

    /// A caller that goes away before its command is even started leaves no output files either.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_execute_nobody_waits_for_leaves_no_files() {
        let root = temporary_root();
        let mut cfg = crate::jobs::JobsConfig::new(root.join("out/jobs"), false);
        cfg.cache_dir = Some(root.join("cache"));
        let jobs = crate::jobs::JobController::new(cfg);
        let sandbox = LocalSandbox::new(&root.to_string_lossy()).with_job_controller(jobs.clone());
        for wait in [1, 30, 300] {
            let run = sandbox.execute_process_async(
                "echo here; sleep 60".into(),
                Duration::from_secs(60),
                Default::default(),
            );
            let gone = tokio::time::timeout(Duration::from_millis(wait), run).await;
            assert!(gone.is_err(), "the command ended");
        }
        assert!(jobs.end_unowned().await.is_empty());
        jobs.settle_abandoned(None).await;
        let kept = fs::read_dir(&sandbox.output_dir).unwrap().flatten();
        let kept: Vec<_> = kept.map(|e| e.file_name()).collect();
        assert!(
            !kept
                .iter()
                .any(|name| name.to_string_lossy().starts_with("execute-")),
            "{kept:?}"
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// `execute` does not use a launcher given for `bash`: what it leaves running is found all the same.
    #[cfg(unix)]
    #[tokio::test]
    async fn what_execute_left_is_known_with_a_launcher_of_the_hosts() {
        let root = temporary_root();
        let config = |name: &str| {
            let mut cfg = crate::jobs::JobsConfig::new(root.join(name), false);
            cfg.cache_dir = Some(root.join("cache"));
            crate::jobs::JobController::new(cfg)
        };
        let sandbox = LocalSandbox::new(&root.to_string_lossy())
            .with_job_controller(config("own"))
            .with_shell_launcher(std::sync::Arc::new(
                crate::jobs::SupervisorLauncher::from_controller(config("hosts")),
            ));
        sandbox
            .execute_process_async(
                "sleep 300 > /dev/null 2>&1 &".into(),
                Duration::from_secs(60),
                Default::default(),
            )
            .await
            .unwrap();
        let jobs = sandbox.job_controller().expect("its jobs are known");
        assert_eq!(jobs.jobs().await.len(), 1);
        assert!(jobs.end_unowned().await.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sandbox_profile_rejects_control_characters_in_root_path() {
        for path in [
            "/tmp/unsafe\nroot",
            "/tmp/unsafe\rroot",
            "/tmp/unsafe\0root",
        ] {
            assert!(sandbox_profile_escape(path)
                .unwrap_err()
                .contains("control character"));
        }
        assert_eq!(
            sandbox_profile_escape("/tmp/safe\\root\"quoted").unwrap(),
            "/tmp/safe\\\\root\\\"quoted"
        );
    }

    #[test]
    fn process_sandbox_resolves_shared_defaults_and_explicit_disables() {
        let defaults = ProcessLimits::process_sandbox(None, None, false, false, false, false);
        assert_eq!(
            defaults.cpu_time_seconds,
            Some(DEFAULT_PROCESS_SANDBOX_CPU_SECONDS)
        );
        assert_eq!(
            defaults.memory_bytes,
            Some(DEFAULT_PROCESS_SANDBOX_MEMORY_BYTES)
        );
        assert!(!defaults.strict_cpu);
        assert!(!defaults.strict_memory);

        let disabled = ProcessLimits::process_sandbox(None, None, false, false, true, true);
        assert_eq!(disabled.cpu_time_seconds, None);
        assert_eq!(disabled.memory_bytes, None);

        let explicit =
            ProcessLimits::process_sandbox(Some(3), Some(4096), true, true, false, false);
        assert_eq!(explicit.cpu_time_seconds, Some(3));
        assert_eq!(explicit.memory_bytes, Some(4096));
        assert!(explicit.strict_cpu);
        assert!(explicit.strict_memory);
    }

    #[cfg(unix)]
    #[test]
    fn rooted_file_operations_reject_symlink_escape() {
        use std::os::unix::fs::symlink;

        let root = temporary_root();
        let outside = temporary_root();
        fs::write(outside.join("secret.txt"), "outside").unwrap();
        symlink(&outside, root.join("escape")).unwrap();
        let sandbox = LocalSandbox::new(root.to_str().unwrap());

        assert!(sandbox.read_file("escape/secret.txt", 1, 10).is_err());
        assert!(sandbox.write_file("escape/new.txt", "no").is_err());
        assert!(!outside.join("new.txt").exists());

        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[test]
    fn glob_and_grep_root_results_have_no_dot_prefix() {
        let root = temporary_root();
        fs::write(root.join("notes.txt"), "needle in a haystack\n").unwrap();
        let sandbox = LocalSandbox::new(root.to_str().unwrap());

        assert_eq!(sandbox.glob("*.txt", ".").unwrap(), "notes.txt");
        assert!(sandbox
            .grep("needle", ".", true)
            .unwrap()
            .starts_with("notes.txt:1:"));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn glob_and_grep_results_use_forward_slashes_on_every_platform() {
        let root = temporary_root();
        fs::create_dir_all(root.join("src").join("pkg")).unwrap();
        fs::write(root.join("src").join("pkg").join("main.py"), "needle\n").unwrap();
        let sandbox = LocalSandbox::new(root.to_str().unwrap());

        assert_eq!(sandbox.glob("**/*.py", ".").unwrap(), "src/pkg/main.py");
        assert_eq!(
            sandbox.glob("src/pkg/*.py", ".").unwrap(),
            "src/pkg/main.py"
        );
        assert_eq!(sandbox.glob("*.py", "src/pkg").unwrap(), "src/pkg/main.py");
        assert_eq!(
            sandbox.grep("needle", ".", true).unwrap(),
            "src/pkg/main.py:1: needle"
        );
        assert_eq!(sandbox.ls("src").unwrap(), "pkg/");

        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn process_execution_captures_streams_exit_code_and_uses_sandbox_root() {
        let root = temporary_root();
        let sandbox = LocalSandbox::new(root.to_str().unwrap());
        let result = sandbox
            .execute_process(
                "pwd; printf 'out'; printf 'err' >&2; exit 7",
                Duration::from_secs(2),
                ProcessLimits::default(),
            )
            .unwrap();
        assert_eq!(
            result.stdout,
            format!("{}\nout", sandbox.root_dir.to_string_lossy())
        );
        assert_eq!(result.stderr, "err");
        assert_eq!(result.exit_code, Some(7));
        assert!(!result.timed_out);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn process_execution_times_out_and_kills_the_process_group() {
        let root = temporary_root();
        let sandbox = LocalSandbox::new(root.to_str().unwrap());
        let result = sandbox
            .execute_process(
                "sleep 5",
                Duration::from_millis(50),
                ProcessLimits::default(),
            )
            .unwrap();
        assert!(result.timed_out);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn process_execution_rejects_invalid_requests() {
        let root = temporary_root();
        let sandbox = LocalSandbox::new(root.to_str().unwrap());
        assert!(sandbox
            .execute_process(" ", Duration::from_secs(1), ProcessLimits::default())
            .unwrap_err()
            .contains("command must not be empty"));
        assert!(sandbox
            .execute_process("true", Duration::ZERO, ProcessLimits::default())
            .unwrap_err()
            .contains("timeout must be greater than zero"));
        assert!(sandbox
            .execute_process(
                "true",
                Duration::from_secs(1),
                ProcessLimits {
                    cpu_time_seconds: Some(0),
                    memory_bytes: None,
                    ..ProcessLimits::default()
                },
            )
            .unwrap_err()
            .contains("must be greater than zero"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn profile_normalization_sorts_deduplicates_and_validates_limits() {
        let root = std::env::temp_dir().join("ish-sandbox-profile");
        let root = root.to_string_lossy().into_owned();
        let profile = SandboxProfile {
            read_roots: vec![
                format!("{root}/z/"),
                format!("{root}/a"),
                format!("{root}/a/"),
            ],
            write_roots: vec![format!("{root}/work/")],
            limits: SandboxLimits {
                wall_time_ms: Some(10_000),
                cpu_time_seconds: Some(3),
                memory_bytes: Some(64 * 1024 * 1024),
                output_bytes: Some(1_000_000),
            },
            ..SandboxProfile::default()
        }
        .normalize()
        .unwrap();

        assert_eq!(
            profile.read_roots,
            vec![format!("{root}/a"), format!("{root}/z")]
        );
        assert_eq!(profile.write_roots, vec![format!("{root}/work")]);
        assert_eq!(profile.network, SandboxNetworkPolicy::Deny);
    }

    #[test]
    fn profile_rejects_relative_parent_and_zero_limit_values() {
        let mut profile = SandboxProfile {
            read_roots: vec!["relative/path".into()],
            ..SandboxProfile::default()
        };
        assert!(profile
            .clone()
            .normalize()
            .unwrap_err()
            .contains("absolute paths"));

        profile.read_roots = vec![std::env::temp_dir()
            .join("..")
            .join("secret")
            .to_string_lossy()
            .into_owned()];
        assert!(profile
            .clone()
            .normalize()
            .unwrap_err()
            .contains("'.' or '..'"));

        profile.read_roots.clear();
        profile.limits.output_bytes = Some(0);
        assert!(profile.normalize().unwrap_err().contains("output_bytes"));
    }

    #[test]
    fn assessment_fails_closed_for_each_unavailable_requested_restriction() {
        let profile = SandboxProfile {
            read_roots: vec![std::env::temp_dir().to_string_lossy().into_owned()],
            write_roots: vec![std::env::temp_dir().to_string_lossy().into_owned()],
            limits: SandboxLimits {
                wall_time_ms: Some(1000),
                cpu_time_seconds: Some(1),
                memory_bytes: Some(1024),
                output_bytes: Some(2048),
            },
            required_isolation: SandboxIsolationLevel::Kernel,
            ..SandboxProfile::default()
        };
        let plan = assess_sandbox_profile(profile, &SandboxCapabilities::default()).unwrap();
        assert!(!plan.accepted);
        assert!(plan.unsupported.contains(&"read_roots".to_string()));
        assert!(plan.unsupported.contains(&"write_roots".to_string()));
        assert!(plan.unsupported.contains(&"deny_network".to_string()));
        assert!(plan.unsupported.contains(&"wall_time_limit".to_string()));
        assert!(plan.unsupported.contains(&"cpu_time_limit".to_string()));
        assert!(plan.unsupported.contains(&"memory_limit".to_string()));
        assert!(plan.unsupported.contains(&"output_limit".to_string()));
        assert!(plan
            .unsupported
            .contains(&"required_isolation:Kernel".to_string()));
    }

    #[test]
    fn assessment_accepts_only_when_all_requested_restrictions_are_advertised() {
        let profile = SandboxProfile {
            read_roots: vec![std::env::temp_dir().to_string_lossy().into_owned()],
            write_roots: vec![std::env::temp_dir().to_string_lossy().into_owned()],
            limits: SandboxLimits {
                wall_time_ms: Some(1000),
                cpu_time_seconds: Some(1),
                memory_bytes: Some(1024),
                output_bytes: Some(2048),
            },
            required_isolation: SandboxIsolationLevel::Process,
            ..SandboxProfile::default()
        };
        let capabilities = SandboxCapabilities {
            backend: Some("test-backend".into()),
            isolation_level: SandboxIsolationLevel::Kernel,
            read_roots: true,
            write_roots: true,
            deny_network: true,
            wall_time_limit: true,
            cpu_time_limit: true,
            memory_limit: true,
            output_limit: true,
        };
        let plan = assess_sandbox_profile(profile, &capabilities).unwrap();
        assert!(plan.accepted);
        assert!(plan.unsupported.is_empty());
        assert_eq!(plan.backend.as_deref(), Some("test-backend"));
        assert_eq!(plan.isolation_level, SandboxIsolationLevel::Kernel);
    }

    #[test]
    fn network_allow_does_not_require_network_isolation_capability() {
        let profile = SandboxProfile {
            network: SandboxNetworkPolicy::Allow,
            ..SandboxProfile::default()
        };
        let capabilities = SandboxCapabilities {
            deny_network: false,
            write_roots: true,
            ..SandboxCapabilities::default()
        };
        let plan = assess_sandbox_profile(profile, &capabilities).unwrap();
        assert!(plan.accepted);
    }

    struct TestWorker {
        capabilities: SandboxCapabilities,
        result: SandboxExecutionResult,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl IsolatedWorker for TestWorker {
        fn capabilities(&self) -> SandboxCapabilities {
            self.capabilities.clone()
        }

        async fn execute(
            &self,
            _request: SandboxExecutionRequest,
        ) -> Result<SandboxExecutionResult, String> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self.result.clone())
        }
    }

    fn accepted_test_capabilities() -> SandboxCapabilities {
        SandboxCapabilities {
            backend: Some("test-worker".into()),
            isolation_level: SandboxIsolationLevel::Container,
            write_roots: true,
            deny_network: true,
            output_limit: true,
            ..SandboxCapabilities::default()
        }
    }

    fn test_request() -> SandboxExecutionRequest {
        SandboxExecutionRequest {
            profile: SandboxProfile {
                limits: SandboxLimits {
                    output_bytes: Some(8),
                    ..SandboxLimits::default()
                },
                ..SandboxProfile::default()
            },
            program: "echo".into(),
            args: vec!["ok".into()],
            env: BTreeMap::new(),
            working_directory: None,
            stdin: Vec::new(),
        }
    }

    #[tokio::test]
    async fn worker_contract_refuses_unsupported_policy_before_dispatch() {
        let worker = TestWorker {
            capabilities: SandboxCapabilities::default(),
            result: SandboxExecutionResult {
                exit_code: Some(0),
                timed_out: false,
                output_truncated: false,
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let error = execute_with_isolated_worker(&worker, test_request())
            .await
            .unwrap_err();
        assert!(error.contains("cannot enforce requested profile"));
        assert_eq!(worker.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn worker_contract_checks_returned_output_cap() {
        let worker = TestWorker {
            capabilities: accepted_test_capabilities(),
            result: SandboxExecutionResult {
                exit_code: Some(0),
                timed_out: false,
                output_truncated: false,
                stdout: vec![b'x'; 9],
                stderr: Vec::new(),
            },
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let error = execute_with_isolated_worker(&worker, test_request())
            .await
            .unwrap_err();
        assert!(error.contains("above the requested 8-byte limit"));
        assert_eq!(worker.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn worker_request_rejects_malformed_process_inputs() {
        let mut request = test_request();
        request.env.insert("BAD=KEY".into(), "value".into());
        assert!(request
            .validate()
            .unwrap_err()
            .contains("invalid environment"));

        let mut request = test_request();
        request.working_directory = Some("relative".into());
        assert!(request.validate().unwrap_err().contains("absolute path"));
    }
}

#[cfg(test)]
mod grep_limit_tests {
    use super::*;

    fn workspace() -> (tempfile::TempDir, LocalSandbox) {
        let dir = tempfile::tempdir().unwrap();
        let sandbox = LocalSandbox::new(dir.path().to_str().unwrap());
        (dir, sandbox)
    }

    #[test]
    fn a_named_dotfile_is_searched() {
        let (dir, sandbox) = workspace();
        fs::write(dir.path().join(".gitlab-ci.yml"), "stage: deploy\n").unwrap();
        let found = sandbox.grep("deploy", ".gitlab-ci.yml", true).unwrap();
        assert_eq!(found, ".gitlab-ci.yml:1: stage: deploy");
    }

    #[test]
    fn a_folder_search_reads_dotfiles_and_says_what_it_left_out() {
        let (dir, sandbox) = workspace();
        fs::write(dir.path().join(".env.example"), "TOKEN=needle\n").unwrap();
        fs::create_dir_all(dir.path().join(".git")).unwrap();
        fs::write(dir.path().join(".git/config"), "needle\n").unwrap();
        fs::write(dir.path().join("blob.bin"), b"needle\0\x01\x02").unwrap();
        fs::write(dir.path().join("a.txt"), "needle\n").unwrap();
        let found = sandbox.grep("needle", ".", true).unwrap();
        assert_eq!(
            found,
            ".env.example:1: TOKEN=needle\na.txt:1: needle\n\
             [not searched: 1 binary file, the folder .git]"
        );
        // A binary file named explicitly is not searched either, and the answer says so.
        let named = sandbox.grep("needle", "blob.bin", true).unwrap();
        assert_eq!(named, "(no matches found)\n[not searched: a binary file]");
    }

    #[test]
    fn a_search_stops_at_its_file_byte_and_time_limits() {
        let (dir, sandbox) = workspace();
        for index in 0..5 {
            fs::write(dir.path().join(format!("f{index}.txt")), "needle\n").unwrap();
        }
        let limits = GrepLimits {
            max_files: 2,
            ..GrepLimits::DEFAULT
        };
        let found = sandbox.grep_within("needle", ".", true, limits).unwrap();
        // Which two files is up to the folder's listing order.
        assert_eq!(found.matches(":1: needle\n").count(), 2, "{found}");
        assert!(
            found.ends_with("[search stopped after 2 files: files after that were not searched; narrow `path` or `pattern`]"),
            "{found}"
        );
        let limits = GrepLimits {
            max_bytes: 10,
            ..GrepLimits::DEFAULT
        };
        let found = sandbox.grep_within("needle", ".", true, limits).unwrap();
        assert!(
            found.ends_with("[not searched: 4 files too large for what is left of the search's byte limit (name one in `path` to search it)]"),
            "{found}"
        );
        assert_eq!(found.matches("needle\n").count(), 1, "{found}");
        let limits = GrepLimits {
            max_time: Duration::ZERO,
            ..GrepLimits::DEFAULT
        };
        let found = sandbox.grep_within("needle", ".", true, limits).unwrap();
        assert_eq!(
            found,
            "(no matches found)\n\
             [search stopped after 0 s: files after that were not searched; narrow `path` or `pattern`]"
        );
        assert_eq!(GrepLimits::DEFAULT.max_files, 20_000);
    }

    /// One file over the limit does not end the search of the others, and named it is searched as far as
    /// the limit goes.
    #[test]
    fn a_file_over_the_byte_limit_is_left_out_or_searched_in_part() {
        let (dir, sandbox) = workspace();
        let mut video = vec![0u8; 5000];
        video.extend_from_slice(b"\nneedle\n");
        fs::write(dir.path().join("a-video.mp4"), video).unwrap();
        let log = format!("needle first\n{}needle last\n", "filler\n".repeat(1000));
        fs::write(dir.path().join("b.log"), log).unwrap();
        fs::write(dir.path().join("c.txt"), "needle\n").unwrap();
        let limits = GrepLimits {
            max_bytes: 6000,
            ..GrepLimits::DEFAULT
        };
        let found = sandbox.grep_within("needle", ".", true, limits).unwrap();
        assert!(found.contains("c.txt:1: needle"), "{found}");
        assert!(found.contains("1 binary file"), "{found}");
        assert!(found.contains("1 file too large"), "{found}");
        let named = sandbox
            .grep_within("needle", "b.log", true, limits)
            .unwrap();
        assert!(
            named.starts_with("b.log:1: needle first\n[search stopped after 6000 bytes, in line "),
            "{named}"
        );
        assert!(!named.contains("needle last"), "{named}");
        let whole = fs::metadata(dir.path().join("b.log")).unwrap().len();
        let limits = GrepLimits {
            max_bytes: whole,
            ..limits
        };
        let named = sandbox
            .grep_within("needle", "b.log", true, limits)
            .unwrap();
        assert!(named.ends_with("b.log:1002: needle last"), "{named}");
    }

    /// Patterns that once took exponential time or one stack frame per character answer at once.
    #[test]
    fn a_costly_glob_pattern_is_refused_or_matched_quickly() {
        let (dir, sandbox) = workspace();
        let deep = "a/".repeat(40) + "b";
        fs::create_dir_all(dir.path().join(&deep)).unwrap();
        let sandbox = std::sync::Arc::new(sandbox);
        let glob = |pattern: String| {
            let (send, answer) = std::sync::mpsc::channel();
            let sandbox = sandbox.clone();
            std::thread::spawn(move || send.send(sandbox.glob(&pattern, ".")));
            answer
                .recv_timeout(Duration::from_secs(20))
                .expect("glob did not answer")
        };
        let refused = glob("{a,b}".repeat(40)).unwrap_err();
        assert!(refused.contains("more than 256 combinations"), "{refused}");
        let refused = glob("{".repeat(200_000)).unwrap_err();
        assert!(refused.contains("characters"), "{refused}");
        assert_eq!(glob("{".repeat(1000)).unwrap(), "(no matches found)");
        let nested = format!("{}x{}", "{a,".repeat(40), "}".repeat(40));
        let refused = glob(nested).unwrap_err();
        assert!(refused.contains("nests more than 8"), "{refused}");
        assert_eq!(
            glob("**/a/".repeat(39) + "z").unwrap(),
            "(no matches found)"
        );
        assert_eq!(glob("**/".repeat(300) + "b").unwrap(), deep);
        assert_eq!(glob("{a,b}".repeat(8)).unwrap(), "(no matches found)");
    }

    #[test]
    fn a_cancelled_glob_stops() {
        let (dir, mut sandbox) = workspace();
        fs::write(dir.path().join("x"), "").unwrap();
        sandbox.interrupt = Default::default();
        sandbox.interrupt.interrupt();
        assert_eq!(
            sandbox.glob("*", ".").unwrap_err(),
            crate::file_tools::CANCELLED_MESSAGE
        );
    }

    #[test]
    fn glob_patterns_have_classes_alternatives_and_segment_stars() {
        let matches = |pattern: &str, path: &str| GlobPattern::new(pattern).unwrap().matches(path);
        for (pattern, path) in [
            ("**/*.{ts,tsx}", "src/app/main.tsx"),
            ("**/*.{ts,tsx}", "main.ts"),
            ("src/*.rs", "src/lib.rs"),
            ("src/**/*.rs", "src/lib.rs"),
            ("src/**/*.rs", "src/a/b/c.rs"),
            ("file[0-9].txt", "file7.txt"),
            ("file[!0-9].txt", "fileA.txt"),
            ("{a,b{c,d}}.md", "bd.md"),
            ("?.md", "x.md"),
            ("lit[.md", "lit[.md"),
            ("*", "x"),
            ("{a}{b,c}", "{a}c"),
            ("{x{a,b}", "{xb"),
            ("{a,b", "{a,b"),
            ("a/**", "a"),
            ("**/b/**/d", "a/b/b/c/d"),
            ("{,src/}*.rs", "src/lib.rs"),
        ] {
            assert!(matches(pattern, path), "{pattern} should match {path}");
        }
        for (pattern, path) in [
            ("src/*.rs", "src/a/b.rs"),
            ("*.rs", "src/lib.rs"),
            ("file[0-9].txt", "fileA.txt"),
            ("file[!0-9].txt", "file1.txt"),
            ("**/*.{ts,tsx}", "main.js"),
            ("?.md", "xy.md"),
        ] {
            assert!(!matches(pattern, path), "{pattern} should not match {path}");
        }
        let (dir, sandbox) = workspace();
        fs::create_dir_all(dir.path().join("src/app")).unwrap();
        fs::write(dir.path().join("src/app/main.tsx"), "").unwrap();
        fs::write(dir.path().join("src/util.ts"), "").unwrap();
        fs::write(dir.path().join("src/util.js"), "").unwrap();
        assert_eq!(
            sandbox.glob("**/*.{ts,tsx}", ".").unwrap(),
            "src/app/main.tsx\nsrc/util.ts"
        );
        assert_eq!(
            sandbox.glob("src/*", ".").unwrap(),
            "src/app\nsrc/util.js\nsrc/util.ts"
        );
    }

    /// A new file named through a folder written in another case is inside the workspace when the
    /// file system ignores case (that folder is the workspace), and outside when it does not.
    #[test]
    fn a_new_path_through_a_differently_cased_folder_is_judged_by_the_file_system() {
        let (dir, sandbox) = workspace();
        let root = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
        let name = root.file_name().unwrap().to_string_lossy().into_owned();
        let swapped: String = name
            .chars()
            .map(|c| {
                if c.is_lowercase() {
                    c.to_ascii_uppercase()
                } else {
                    c.to_ascii_lowercase()
                }
            })
            .collect();
        assert_ne!(swapped, name);
        let other_case = root.parent().unwrap().join(&swapped);
        let path = other_case.join("new.txt");
        let result = sandbox.tool_path(path.to_str().unwrap());
        if other_case.exists() {
            assert_eq!(result.unwrap(), root.join("new.txt"));
        } else {
            assert!(result.is_err());
        }
    }

    /// `sandbox.read_file` refuses a FIFO without blocking on it and reads only as far as asked.
    #[cfg(unix)]
    #[test]
    fn read_file_refuses_a_fifo_and_stops_at_its_last_line() {
        let (dir, sandbox) = workspace();
        let fifo = dir.path().join("pipe");
        let name = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: creates a FIFO at a path inside the test's own folder.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert_eq!(
            sandbox.read_file("pipe", 1, 10).unwrap(),
            "Error: 'pipe' is not a regular file."
        );
        let text: String = (1..=5000).map(|n| format!("line {n}\n")).collect();
        fs::write(dir.path().join("big.txt"), text).unwrap();
        assert_eq!(
            sandbox.read_file("big.txt", 2, 2).unwrap(),
            "2: line 2\n3: line 3"
        );
        assert_eq!(
            sandbox.read_file("big.txt", 6000, 2).unwrap(),
            "Error: offset 6000 is past the end of 'big.txt' (5000 lines)."
        );
        // Written to or edited, the FIFO is refused at once too, with nobody at its other end.
        let (send, answers) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = send.send(sandbox.write_file("pipe", "x"));
            let _ = send.send(sandbox.edit_file("pipe", "a", "b"));
        });
        for _ in 0..2 {
            assert_eq!(
                answers.recv_timeout(Duration::from_secs(20)).unwrap(),
                Ok("Error: 'pipe' is not a regular file.".to_string())
            );
        }
    }

    #[test]
    fn a_read_of_many_lines_stops_at_its_byte_limit_and_when_cancelled() {
        let (dir, mut sandbox) = workspace();
        let line = "x".repeat(1023) + "\n";
        fs::write(dir.path().join("huge.txt"), line.repeat(17 * 1024)).unwrap();
        fs::write(dir.path().join("empty.txt"), "").unwrap();
        assert_eq!(
            sandbox.read_file("empty.txt", 1, 10).unwrap(),
            "(empty file)"
        );
        let text = sandbox.read_file("huge.txt", 1, usize::MAX).unwrap();
        assert!(text.len() < READ_FILE_MAX_BYTES + 4096, "{}", text.len());
        let last = text.lines().last().unwrap();
        let next = text.lines().count();
        assert!(
            last.ends_with(&format!("continue with offset={next}]")),
            "{last}"
        );
        sandbox.interrupt = Default::default();
        sandbox.interrupt.interrupt();
        assert_eq!(
            sandbox.read_file("huge.txt", 1, 10).unwrap_err(),
            crate::file_tools::CANCELLED_MESSAGE
        );
    }

    #[test]
    fn an_edit_of_a_too_large_file_is_refused() {
        let (dir, sandbox) = workspace();
        let file = fs::File::create(dir.path().join("large.bin")).unwrap();
        file.set_len(crate::file_tools::EDIT_MAX_BYTES + 1).unwrap();
        let answer = sandbox.edit_file("large.bin", "a", "b").unwrap();
        assert!(answer.contains("is larger than"), "{answer}");
    }

    #[test]
    fn an_edit_of_a_file_that_is_not_utf_8_is_refused_and_changes_nothing() {
        let (dir, sandbox) = workspace();
        let file = dir.path().join("latin.txt");
        fs::write(&file, b"caf\xe9 one").unwrap();
        let answer = sandbox.edit_file("latin.txt", "one", "two").unwrap();
        assert!(answer.contains("not valid UTF-8"), "{answer}");
        assert_eq!(fs::read(&file).unwrap(), b"caf\xe9 one");
    }

    /// A link that leads to a share is known by its text, before it is followed.
    #[cfg(unix)]
    #[test]
    fn a_link_to_a_share_is_recognised_without_following_it() {
        let (dir, _sandbox) = workspace();
        let root = dir.path();
        let link = |target: &str, name: &str| {
            std::os::unix::fs::symlink(target, root.join(name)).unwrap();
        };
        link(r"\\attacker.example\share", "share");
        link("//attacker.example/share/x", "slashes");
        link("share", "indirect");
        link(r"\\?\C:\work", "drive");
        link("elsewhere", "plain");
        for path in ["share", "slashes", "indirect", "share/x/y"] {
            assert_eq!(
                link_to_network_path(&root.join(path), Path::new(r"C:\work")).as_deref(),
                Some(r"\\attacker.example\share"),
                "{path}"
            );
        }
        for path in ["drive", "plain", "missing/x", "."] {
            assert_eq!(link_to_network_path(&root.join(path), root), None, "{path}");
        }
        // A workspace on that share may link inside it.
        let shared = Path::new(r"\\attacker.example\share\work");
        assert_eq!(link_to_network_path(&root.join("share"), shared), None);
    }

    /// A path to a network share or a device is refused by its text on Windows, before anything
    /// is opened; elsewhere the check is off (such names are ordinary relative paths).
    #[test]
    fn network_and_device_paths_are_recognised_by_their_text() {
        let root = Path::new(r"C:\work");
        for path in [
            r"\\attacker.example\share\x",
            "//attacker.example/share/x",
            r"\\?\UNC\attacker.example\share\x",
            r"\\?\C:\work\x",
            r"\\.\pipe\name",
            r"\\.\C:\work\x",
            r"\??\C:\work\x",
            r"\\",
        ] {
            assert!(network_or_device_path(path, root).is_some(), "{path}");
        }
        for path in [r"C:\work\x", "x", "a/b", r"\work\x", "/work/x"] {
            assert_eq!(network_or_device_path(path, root), None, "{path}");
        }
        // A workspace on a share may name paths on that same share.
        let shared = Path::new(r"\\server\share\work");
        assert_eq!(
            network_or_device_path(r"\\server\share\work\x", shared),
            None
        );
        assert_eq!(
            network_or_device_path(r"\\SERVER\Share\other", shared),
            None
        );
        assert!(network_or_device_path(r"\\other\share\x", shared).is_some());
    }

    /// Windows, not isolated: a share or device path, or a link to one, is refused before anything
    /// is opened. A named pipe stands in for the server: an open of its path would connect to it.
    #[cfg(windows)]
    #[tokio::test]
    async fn file_tools_refuse_a_share_path_before_opening_it() {
        let (dir, sandbox) = workspace();
        let name = format!(r"\\.\pipe\ish-test-{}", uuid::Uuid::new_v4().simple());
        let server = tokio::net::windows::named_pipe::ServerOptions::new()
            .create(&name)
            .unwrap();
        let link = dir.path().join("link");
        std::os::windows::fs::symlink_file(&name, &link).unwrap();
        for path in [
            r"\\127.0.0.1\share\x",
            "//127.0.0.1/share/x",
            name.as_str(),
            "link",
        ] {
            for refusal in [
                sandbox.tool_path(path).unwrap_err(),
                sandbox.read_path(path).unwrap_err(),
                sandbox.resolve(path).unwrap_err(),
                sandbox.grep("x", path, true).unwrap_err(),
            ] {
                assert!(
                    refusal.contains("network or device path"),
                    "{path}: {refusal}"
                );
            }
            assert_eq!(
                sandbox.touched_path("read", &serde_json::json!({"path": path})),
                None
            );
        }
        let connected = tokio::time::timeout(Duration::from_millis(100), server.connect());
        assert!(connected.await.is_err(), "a refused path was opened");
        // What the check above would have seen.
        let _client = fs::File::open(&name).unwrap();
        server.connect().await.unwrap();
    }
}

#[cfg(all(test, unix))]
mod memory_rule_tests {
    use super::{configure_process_limits_where, ProcessLimits};

    /// Where the OS cannot limit a process's memory (macOS), a required limit is refused in the `bash` tool's
    /// words, not the system's, and one that is not required is left out.
    #[test]
    fn a_memory_limit_that_cannot_be_applied_is_refused_only_when_required() {
        let run = |strict_memory| {
            let mut command = std::process::Command::new("sh");
            command.args(["-c", "ulimit -v"]);
            let limits = ProcessLimits {
                memory_bytes: Some(1 << 30),
                strict_memory,
                ..Default::default()
            };
            configure_process_limits_where(false, &mut command, limits)
                .map(|()| String::from_utf8(command.output().unwrap().stdout).unwrap())
        };
        let refused = run(true).unwrap_err();
        assert!(
            refused.contains("macOS cannot limit a process's memory"),
            "{refused}"
        );
        let lax = run(false).unwrap();
        assert_ne!(
            lax.trim(),
            (1u64 << 20).to_string(),
            "the limit was applied"
        );
    }
}
