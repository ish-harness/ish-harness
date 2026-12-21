use crate::permissions::fnmatch_simple;
use async_trait::async_trait;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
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
    /// Stable, implementation-defined identifier such as `bwrap` or `job_object`.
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
    /// Settings for commands this sandbox runs without per-call values (`sandbox.create` fields).
    pub command_defaults: SandboxCommandDefaults,
    /// The host's statement that ish runs inside a container or VM that exists for this task
    /// (B.0). Defaults to false. When true the shell inherits the process environment (minus
    /// ish's credentials) and ish's file tools may use absolute paths outside the workspace.
    pub isolated: bool,
    /// Folder holding the full output of every tool result too large to inline (B.2).
    pub output_dir: PathBuf,
    /// Names of variables ish reads secrets from, besides the standard provider key variables;
    /// they and every variable sharing a value with them are kept out of the shell (B.1).
    pub secret_env_vars: Vec<String>,
    /// Launches `bash` tool calls. `None`: the job supervisor, created at the first call (its
    /// own fallback is process-group-only control).
    pub shell_launcher: Option<std::sync::Arc<dyn crate::shell::ShellLauncher>>,
    default_launcher:
        std::sync::Arc<std::sync::OnceLock<std::sync::Arc<crate::jobs::SupervisorLauncher>>>,
    /// Path of the full-output file of the latest `bash` call (for the `tool_end` event).
    pub last_output_path: std::sync::Arc<parking_lot::Mutex<Option<PathBuf>>>,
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

impl LocalSandbox {
    pub fn new(root_dir: &str) -> Self {
        let p = Path::new(root_dir);
        let _ = fs::create_dir_all(p);
        let canon = ish_data_plane::paths::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        Self {
            root_dir: canon,
            command_defaults: SandboxCommandDefaults::default(),
            isolated: false,
            output_dir: std::env::temp_dir()
                .join("ish-tool-output")
                .join(uuid::Uuid::new_v4().simple().to_string()),
            secret_env_vars: Vec::new(),
            shell_launcher: None,
            default_launcher: Default::default(),
            last_output_path: Default::default(),
        }
    }

    /// Declare whether ish runs inside a container or VM that exists for this task (B.0).
    pub fn with_isolated(mut self, isolated: bool) -> Self {
        self.isolated = isolated;
        self
    }

    /// Store full tool outputs in `dir` (created when first used).
    pub fn with_output_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.output_dir = dir.into();
        self
    }

    /// Name more variables ish reads secrets from; the shell never sees them (B.1).
    pub fn with_secret_env_vars(mut self, names: Vec<String>) -> Self {
        self.secret_env_vars = names;
        self
    }

    /// Run `bash` tool calls through `launcher` instead of the process-group default.
    pub fn with_shell_launcher(
        mut self,
        launcher: std::sync::Arc<dyn crate::shell::ShellLauncher>,
    ) -> Self {
        self.shell_launcher = Some(launcher);
        self
    }

    /// The launcher `bash` calls use: the one set with `with_shell_launcher`, else the job
    /// supervisor over `<output_dir>/jobs`, built once and shared by clones of this sandbox.
    pub fn launcher(&self) -> std::sync::Arc<dyn crate::shell::ShellLauncher> {
        if let Some(launcher) = &self.shell_launcher {
            return launcher.clone();
        }
        self.default_launcher
            .get_or_init(|| {
                std::sync::Arc::new(crate::jobs::SupervisorLauncher::new(
                    crate::jobs::JobsConfig::new(self.output_dir.join("jobs"), self.isolated),
                ))
            })
            .clone()
    }

    /// The default supervisor's job controller (`jobs()`, `end_job`, `close_session`, events);
    /// `None` when a custom launcher was set.
    pub fn job_controller(&self) -> Option<crate::jobs::JobController> {
        match &self.shell_launcher {
            Some(_) => None,
            None => {
                let launcher = self.launcher();
                drop(launcher);
                self.default_launcher.get().map(|l| l.controller())
            }
        }
    }

    /// A sandbox whose commands use `defaults` when a call gives no timeout or limits.
    pub fn with_command_defaults(mut self, defaults: SandboxCommandDefaults) -> Self {
        self.command_defaults = defaults;
        self
    }

    /// Reports the host kernel sandbox available to this runtime, if any.
    pub fn kernel_isolation_backend(&self) -> Option<&'static str> {
        #[cfg(target_os = "macos")]
        let candidates = &["sandbox-exec"];
        #[cfg(target_os = "linux")]
        let candidates = &["bwrap"];
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let candidates: &[&str] = &[];
        candidates
            .iter()
            .copied()
            .find(|name| executable_available(name))
    }

    /// Executes a command only through the detected kernel sandbox backend.
    /// If no backend is available, execution fails closed.
    pub fn execute_kernel_process(
        &self,
        command: &str,
        timeout: Duration,
        limits: ProcessLimits,
        network: bool,
    ) -> Result<ProcessExecution, String> {
        let (wrapped, backend) = self.kernel_isolated_command(command, network)?;
        let mut result = self.execute_process(&wrapped, timeout, limits)?;
        result.isolation_backend = Some(backend.to_string());
        Ok(result)
    }

    /// The shell command that runs `command` under this host's kernel isolation backend, and that
    /// backend's name; an error when the host has none (commands never run unrestricted).
    pub fn kernel_isolated_command(
        &self,
        command: &str,
        network: bool,
    ) -> Result<(String, &'static str), String> {
        let backend = self.kernel_isolation_backend().ok_or_else(|| {
            "Kernel isolation is unavailable; refusing to run unrestricted.".to_string()
        })?;
        let wrapped = match backend {
            "sandbox-exec" => {
                let root = sandbox_profile_escape(&self.root_dir.to_string_lossy())?;
                let temp_root = ish_data_plane::paths::canonicalize(std::env::temp_dir())
                    .ok()
                    .and_then(|path| approved_macos_temp_root(&path))
                    .map(|path| sandbox_profile_escape(&path.to_string_lossy()))
                    .transpose()?;
                let profile = macos_sandbox_profile(&root, temp_root.as_deref(), network);
                format!(
                    "sandbox-exec -p {} /bin/sh -c {}",
                    shell_quote(&profile),
                    shell_quote(command)
                )
            }
            "bwrap" => {
                let network_namespace = if network { "" } else { "--unshare-net " };
                format!(
                    "bwrap --ro-bind / / --tmpfs /tmp --dir /tmp/workspace --bind {} /tmp/workspace --dev /dev --proc /proc {network_namespace}--chdir /tmp/workspace /bin/sh -c {}",
                    shell_quote(&self.root_dir.to_string_lossy()),
                    shell_quote(command)
                )
            }
            _ => return Err("Kernel isolation backend is unsupported".into()),
        };
        Ok((wrapped, backend))
    }

    pub fn resolve(&self, rel: &str) -> Result<PathBuf, String> {
        let resolved = self.resolve_unchecked(rel);
        if ish_data_plane::paths::strip_canonical_prefix(&resolved, &self.root_dir).is_none() {
            return Err(format!(
                "Access denied: '{}' outside '{}'.",
                rel,
                self.root_dir.display()
            ));
        }
        Ok(resolved)
    }

    /// The absolute path `rel` names (symlinks and `..` resolved), wherever it lies.
    pub(crate) fn resolve_unchecked(&self, rel: &str) -> PathBuf {
        let rel_path = Path::new(rel);
        let joined = if rel_path.is_absolute() {
            rel_path.to_path_buf()
        } else {
            self.root_dir.join(rel_path)
        };

        let resolved = if let Ok(c) = ish_data_plane::paths::canonicalize(&joined) {
            c
        } else {
            let mut normalized = PathBuf::new();
            for comp in joined.components() {
                match comp {
                    Component::ParentDir => {
                        normalized.pop();
                    }
                    Component::CurDir => {}
                    other => normalized.push(other.as_os_str()),
                }
            }
            // Canonicalize longest existing prefix
            let mut existing = normalized.clone();
            let mut tail = Vec::new();
            while !existing.exists() {
                if let Some(name) = existing.file_name() {
                    tail.push(name.to_os_string());
                    existing.pop();
                } else {
                    break;
                }
            }
            let mut base = ish_data_plane::paths::canonicalize(&existing).unwrap_or(existing);
            for part in tail.into_iter().rev() {
                base.push(part);
            }
            base
        };
        resolved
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
        cap_std::fs::Dir::open_ambient_dir(&self.root_dir, cap_std::ambient_authority())
            .map_err(|error| format!("Sandbox root directory could not be opened: {error}"))
    }

    /// Execute a shell command with its working directory set to this
    /// sandbox's root. The directory is a working-directory constraint, not
    /// an OS filesystem sandbox. Use a sandbox worker or WASI for isolation.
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

    /// Async process execution for host bindings. Dropping the future kills
    /// the child process group, so cancellation also stops shell descendants.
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

        let mut process = shell_command(&command);
        process
            .current_dir(&self.root_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        configure_child_environment(&mut process);
        configure_process_limits(process.as_std_mut(), limits)?;
        prepare_child_signal();
        let child = process
            .spawn()
            .map_err(|error| format!("could not start shell process: {error}"))?;
        let mut process_group = ProcessGroupGuard::new(child.id());
        match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Ok(Ok(output)) => {
                process_group.disarm();
                Ok(ProcessExecution {
                    stdout: String::from_utf8_lossy(&output.stdout).trim().to_string(),
                    stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
                    exit_code: process_exit_code(&output.status),
                    timed_out: false,
                    isolation_backend: None,
                })
            }
            Ok(Err(error)) => Err(format!("could not wait for shell process: {error}")),
            Err(_) => Ok(ProcessExecution {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: None,
                timed_out: true,
                isolation_backend: None,
            }),
        }
    }

    pub fn read_file(&self, path: &str, offset: usize, limit: usize) -> Result<String, String> {
        let relative = self.rooted_path(path)?;
        match self.root_handle()?.open(&relative) {
            Ok(mut file) => {
                if file
                    .metadata()
                    .map(|metadata| metadata.is_dir())
                    .unwrap_or(false)
                {
                    return Ok(format!("Error: '{}' is a directory, not a file.", path));
                }
                let mut bytes = Vec::new();
                if let Err(error) = file.read_to_end(&mut bytes) {
                    return Ok(format!("Error reading file '{}': {}", path, error));
                }
                let text = String::from_utf8_lossy(&bytes);
                let lines: Vec<&str> = text.lines().collect();
                let start = offset.max(1);
                if lines.is_empty() || start > lines.len() {
                    return Ok("(empty file)".to_string());
                }
                let end = lines
                    .len()
                    .min(start.saturating_add(limit).saturating_sub(1));
                let formatted: Vec<String> = lines[start - 1..end]
                    .iter()
                    .enumerate()
                    .map(|(i, l)| format!("{}: {}", start + i, l))
                    .collect();
                if formatted.is_empty() {
                    Ok("(empty file)".to_string())
                } else {
                    Ok(formatted.join("\n"))
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(format!("Error: File '{}' not found.", path))
            }
            Err(e) => Ok(format!("Error reading file '{}': {}", path, e)),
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
        let mut options = cap_std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        match root.open_with(&relative, &options) {
            Ok(mut file) => match file.write_all(content.as_bytes()) {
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
        let mut options = cap_std::fs::OpenOptions::new();
        options.read(true).write(true);
        let mut file = match root.open_with(&relative, &options) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(format!("Error: File '{}' not found.", path));
            }
            Err(e) => return Ok(format!("Error editing file '{}': {}", path, e)),
        };
        let mut bytes = Vec::new();
        if let Err(e) = file.read_to_end(&mut bytes) {
            return Ok(format!("Error editing file '{}': {}", path, e));
        }
        let c = String::from_utf8_lossy(&bytes).into_owned();
        let count = c.matches(target).count();
        if count == 1 {
            let updated = c.replacen(target, replacement, 1);
            return match file.set_len(0).and_then(|()| {
                use std::io::{Seek, SeekFrom};
                file.seek(SeekFrom::Start(0))?;
                file.write_all(updated.as_bytes())
            }) {
                Ok(()) => Ok(format!("Successfully edited '{}'.", path)),
                Err(e) => Ok(format!("Error editing file '{}': {}", path, e)),
            };
        }
        if count > 1 {
            return Ok(format!(
                "Error: Target content occurs {} times in '{}'. Must be unique.",
                count, path
            ));
        }

        // Whitespace-tolerant line-by-line fallback
        let cl: Vec<&str> = c.split_inclusive('\n').collect();
        let tl: Vec<&str> = target.split_inclusive('\n').collect();
        let st: Vec<&str> = tl
            .iter()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .collect();
        if !st.is_empty() && cl.len() >= tl.len() {
            let mut matches = Vec::new();
            for i in 0..=(cl.len() - tl.len()) {
                let slice_trimmed: Vec<&str> = cl[i..i + tl.len()]
                    .iter()
                    .map(|l| l.trim())
                    .filter(|l| !l.is_empty())
                    .collect();
                if slice_trimmed == st {
                    matches.push(i);
                }
            }
            if matches.len() == 1 {
                let idx = matches[0];
                let mut out = String::new();
                for l in &cl[..idx] {
                    out.push_str(l);
                }
                out.push_str(replacement);
                if !replacement.is_empty() && !replacement.ends_with('\n') {
                    out.push('\n');
                }
                for l in &cl[idx + tl.len()..] {
                    out.push_str(l);
                }
                return match file.set_len(0).and_then(|()| {
                    use std::io::{Seek, SeekFrom};
                    file.seek(SeekFrom::Start(0))?;
                    file.write_all(out.as_bytes())
                }) {
                    Ok(()) => Ok(format!(
                        "Successfully edited '{}' (matched with whitespace tolerance).",
                        path
                    )),
                    Err(e) => Ok(format!("Error editing file '{}': {}", path, e)),
                };
            } else if matches.len() > 1 {
                return Ok(format!(
                    "Error: Target content matches {} locations in '{}'.",
                    matches.len(),
                    path
                ));
            }
        }
        Ok(format!("Error: Target content not found in '{}'.", path))
    }

    pub fn delete(&self, path: &str, recursive: bool) -> Result<String, String> {
        let relative = self.rooted_path(path)?;
        let root = self.root_handle()?;
        if relative == Path::new(".") {
            return Ok("Error: Cannot delete the sandbox root directory.".to_string());
        }
        let metadata = match root.symlink_metadata(&relative) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(format!("Error: Path '{}' not found.", path));
            }
            Err(e) => return Ok(format!("Error deleting '{}': {}", path, e)),
        };
        let is_dir = metadata.is_dir();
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

    pub fn ls(&self, path: &str) -> Result<String, String> {
        let relative = self.rooted_path(path)?;
        let root = self.root_handle()?;
        match root.read_dir(&relative) {
            Ok(rd) => {
                let mut entries = Vec::new();
                for entry in rd.flatten() {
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

    fn walk_all(&self, root: &cap_std::fs::Dir, dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = root.read_dir(dir) else {
            return;
        };
        for entry in rd.flatten() {
            let name = entry.file_name();
            let relative = if dir == Path::new(".") {
                PathBuf::from(name)
            } else {
                dir.join(name)
            };
            out.push(relative.clone());
            if entry.file_type().map(|ty| ty.is_dir()).unwrap_or(false) {
                self.walk_all(root, &relative, out);
            }
        }
    }

    pub fn glob(&self, pattern: &str, path: &str) -> Result<String, String> {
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
        } else if let Ok(rd) = root.read_dir(&t) {
            for e in rd.flatten() {
                let name = e.file_name();
                candidates.push(if t == Path::new(".") {
                    PathBuf::from(name)
                } else {
                    t.join(name)
                });
            }
        }
        let clean_pat = pattern.replace("**/", "");
        let mut matched = Vec::new();
        for c in candidates {
            let rel_to_t = virtual_path(c.strip_prefix(&t).unwrap_or(&c));
            let fname = c
                .file_name()
                .map(|n| n.to_string_lossy())
                .unwrap_or_default();
            let is_match = if pattern.starts_with("**/") {
                fnmatch_simple(&fname, &clean_pat) || fnmatch_simple(&rel_to_t, &clean_pat)
            } else {
                fnmatch_simple(&rel_to_t, pattern)
            };
            if is_match {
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

    pub fn grep(&self, query: &str, path: &str, case_sensitive: bool) -> Result<String, String> {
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
        if root
            .metadata(&relative)
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            files.push(relative.clone());
        } else {
            self.walk_all(&root, &relative, &mut files);
        }
        files.sort();
        let mut matches = Vec::new();
        for file_path in files {
            let fname = file_path
                .file_name()
                .map(|n| n.to_string_lossy())
                .unwrap_or_default();
            if fname.starts_with('.')
                || !root
                    .metadata(&file_path)
                    .map(|m| m.is_file())
                    .unwrap_or(false)
            {
                continue;
            }
            if let Ok(mut file) = root.open(&file_path) {
                let mut bytes = Vec::new();
                if file.read_to_end(&mut bytes).is_err() {
                    continue;
                }
                let text = String::from_utf8_lossy(&bytes);
                for (idx, line) in text.lines().enumerate() {
                    if re.is_match(line) {
                        matches.push(format!(
                            "{}:{}: {}",
                            virtual_path(&file_path),
                            idx + 1,
                            line.trim()
                        ));
                        if matches.len() >= 100 {
                            matches.push("... (truncated at 100 matches)".to_string());
                            return Ok(matches.join("\n"));
                        }
                    }
                }
            }
        }
        if matches.is_empty() {
            Ok("(no matches found)".to_string())
        } else {
            Ok(matches.join("\n"))
        }
    }
}

/// Renders a path relative to the sandbox root in the sandbox's virtual form: components joined
/// with `/` on every platform, so tool results and glob patterns do not depend on the host OS.
fn virtual_path(path: &Path) -> String {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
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

/// Do not pass the parent application's credentials or other ambient
/// environment to child processes. Preserve ordinary process-discovery,
/// locale, and temporary-directory settings; a caller may then add explicit
/// child-specific environment values.
pub(crate) fn configure_child_environment(process: &mut tokio::process::Command) {
    process.env_clear();
    for key in [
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
    ] {
        if let Some(value) = std::env::var_os(key) {
            process.env(key, value);
        }
    }
}

#[cfg(unix)]
fn shell_command(command: &str) -> tokio::process::Command {
    use std::os::unix::process::CommandExt;
    let mut process = tokio::process::Command::new("/bin/sh");
    process.arg("-c").arg(command);
    process.as_std_mut().process_group(0);
    process
}

fn executable_available(name: &str) -> bool {
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
        .map(|directory| directory.join(name))
        .any(|candidate| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                candidate.is_file()
                    && fs::metadata(candidate)
                        .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
                        .unwrap_or(false)
            }
            #[cfg(not(unix))]
            {
                candidate.is_file()
            }
        })
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn sandbox_profile_escape(value: &str) -> Result<String, String> {
    if value.contains(['\n', '\r', '\0']) {
        return Err("sandbox root path contains a control character".into());
    }
    Ok(value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn approved_macos_temp_root(path: &Path) -> Option<PathBuf> {
    let per_user_temp = Path::new("/private/var/folders");
    if !path.starts_with(per_user_temp) {
        return None;
    }
    path.ancestors()
        .find(|ancestor| {
            ancestor.file_name().is_some_and(|name| name == "T")
                && ancestor.starts_with(per_user_temp)
        })
        .map(Path::to_path_buf)
}

fn macos_sandbox_profile(
    escaped_root: &str,
    escaped_temp_root: Option<&str>,
    network: bool,
) -> String {
    let network_rule = if network {
        "(allow network*)"
    } else {
        "(deny network*)"
    };
    // Start from a deny-by-default policy. The former `(allow default)` policy
    // only denied writes to a short list of system directories, which left
    // unrelated host paths (including user data) writable from the sandbox.
    let temp_rule = escaped_temp_root
        .map(|path| format!("(allow file-write* (subpath \"{path}\"))\n"))
        .unwrap_or_default();
    format!(
        "(version 1)\n(deny default)\n(allow process*)\n(allow file-read*)\n{network_rule}\n(allow file-write* (subpath \"{escaped_root}\"))\n{temp_rule}(allow file-write* (subpath \"/private/tmp\"))\n(allow file-write* (subpath \"/tmp\"))\n"
    )
}

#[cfg(windows)]
fn shell_command(command: &str) -> tokio::process::Command {
    use std::os::windows::process::CommandExt;
    let mut process = tokio::process::Command::new("cmd.exe");
    // The command line goes to cmd.exe verbatim, as `sh -c` receives it: `arg` would quote it
    // and escape its inner quotes as `\"`, which cmd.exe does not understand.
    process.arg("/C");
    process.as_std_mut().raw_arg(command);
    process
}

#[cfg(not(any(unix, windows)))]
fn shell_command(_command: &str) -> tokio::process::Command {
    tokio::process::Command::new("unsupported-shell")
}

#[cfg(unix)]
pub(crate) fn configure_process_limits(
    process: &mut std::process::Command,
    limits: ProcessLimits,
) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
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

#[cfg(not(unix))]
pub(crate) fn configure_process_limits(
    _process: &mut std::process::Command,
    limits: ProcessLimits,
) -> Result<(), String> {
    if (limits.cpu_time_seconds.is_some() && limits.strict_cpu)
        || (limits.memory_bytes.is_some() && limits.strict_memory)
    {
        return Err("process resource limits are unavailable on this platform".into());
    }
    Ok(())
}

struct ProcessGroupGuard {
    #[cfg(unix)]
    process_id: Option<u32>,
}

impl ProcessGroupGuard {
    fn new(process_id: Option<u32>) -> Self {
        // Only unix tracks the child's process group; elsewhere the id is unused by design.
        #[cfg(not(unix))]
        let _ = process_id;
        Self {
            #[cfg(unix)]
            process_id,
        }
    }

    fn disarm(&mut self) {
        #[cfg(unix)]
        {
            self.process_id = None;
        }
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.process_id.and_then(|value| i32::try_from(value).ok()) {
            // The child was placed in its own process group by shell_command.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
    }
}

fn process_exit_code(status: &std::process::ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status
            .code()
            .or_else(|| status.signal().map(|signal| -signal))
    }
    #[cfg(not(unix))]
    {
        status.code()
    }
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
        #[cfg(unix)]
        let command = "test -z \"${ISH_HARNESS_AUDIT_CANARY+x}\"";
        #[cfg(windows)]
        let command = "if defined ISH_HARNESS_AUDIT_CANARY exit /b 1";
        let mut process = shell_command(command);
        process.env("ISH_HARNESS_AUDIT_CANARY", "harmless-canary-value");
        configure_child_environment(&mut process);
        let output = process.output().await.unwrap();
        assert!(output.status.success());
        assert!(output.stdout.is_empty());
    }

    #[tokio::test]
    async fn explicit_child_environment_survives_parent_environment_clearing() {
        #[cfg(unix)]
        let command = "test \"$ISH_CHILD_CONFIG\" = explicit-value";
        #[cfg(windows)]
        let command = "if not \"%ISH_CHILD_CONFIG%\"==\"explicit-value\" exit /b 1";
        let mut process = shell_command(command);
        configure_child_environment(&mut process);
        process.env("ISH_CHILD_CONFIG", "explicit-value");
        let output = process.output().await.unwrap();
        assert!(output.status.success());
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
    fn macos_kernel_profile_denies_by_default_and_scopes_writes() {
        let profile = macos_sandbox_profile(
            "/workspace/project",
            Some("/private/var/folders/user/T"),
            false,
        );
        assert!(profile.contains("(deny default)"));
        assert!(!profile.contains("(allow default)"));
        assert!(profile.contains("(allow process*)"));
        assert!(profile.contains("(allow file-read*)"));
        assert!(profile.contains("(deny network*)"));
        assert!(profile.contains("(allow file-write* (subpath \"/workspace/project\"))"));
        assert!(profile.contains("(allow file-write* (subpath \"/private/var/folders/user/T\"))"));
        assert!(profile.contains("(allow file-write* (subpath \"/private/tmp\"))"));
        assert!(profile.contains("(allow file-write* (subpath \"/tmp\"))"));
        assert!(!profile.contains("/Users/"));

        let network_profile = macos_sandbox_profile(
            "/workspace/project",
            Some("/private/var/folders/user/T"),
            true,
        );
        assert!(network_profile.contains("(allow network*)"));
        assert!(!network_profile.contains("(deny network*)"));
    }

    #[test]
    fn macos_temp_exception_requires_per_user_temporary_root() {
        assert_eq!(
            approved_macos_temp_root(Path::new("/private/var/folders/98/abcd/T/build-cache")),
            Some(PathBuf::from("/private/var/folders/98/abcd/T"))
        );
        assert_eq!(
            approved_macos_temp_root(Path::new("/Users/example/Documents")),
            None
        );
        assert_eq!(
            approved_macos_temp_root(Path::new("/private/var/folders/98/abcd/C")),
            None
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_kernel_sandbox_allows_workspace_writes_and_blocks_other_host_writes() {
        if !executable_available("sandbox-exec") || !Path::new("/private/var/tmp").is_dir() {
            return;
        }
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir_in("/private/var/tmp").unwrap();
        let outside_file = outside.path().join("must-not-be-created");
        let sandbox = LocalSandbox::new(workspace.path().to_str().unwrap());

        let allowed = sandbox
            .execute_kernel_process(
                "printf allowed > inside.txt",
                Duration::from_secs(3),
                ProcessLimits::default(),
                false,
            )
            .unwrap();
        assert_eq!(allowed.exit_code, Some(0), "{allowed:?}");
        assert_eq!(
            fs::read_to_string(workspace.path().join("inside.txt")).unwrap(),
            "allowed"
        );

        let blocked = sandbox
            .execute_kernel_process(
                &format!(
                    "printf blocked > {}",
                    shell_quote(&outside_file.to_string_lossy())
                ),
                Duration::from_secs(3),
                ProcessLimits::default(),
                false,
            )
            .unwrap();
        assert_ne!(blocked.exit_code, Some(0), "{blocked:?}");
        assert!(!outside_file.exists());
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
