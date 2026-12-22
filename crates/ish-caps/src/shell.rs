//! The `bash` tool's launch side (B.1): the shell's environment, the launcher interface the job
//! supervisor implements, and the process-group-only launcher used when no supervisor is installed.

use crate::os_sandbox::ProcessLimits;
use async_trait::async_trait;
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::path::PathBuf;
use std::time::Duration;

/// Default timeout, in seconds, of a `bash` call (B.1).
pub const DEFAULT_BASH_TIMEOUT_SECONDS: f64 = 300.0;
/// A background log is rotated past this many bytes; the previous file is kept.
pub const BACKGROUND_LOG_ROTATE_BYTES: u64 = 10 * 1024 * 1024;

/// One `bash` call, as the launcher receives it.
#[derive(Clone, Debug)]
pub struct ShellCallRequest {
    /// Identifier of the call; names its output files.
    pub call_id: String,
    /// The shell program (`bash`).
    pub shell: PathBuf,
    /// The command text, passed as `bash -c <command>`.
    pub command: String,
    /// Working directory of the call.
    pub cwd: PathBuf,
    /// The complete environment of the shell (nothing is inherited).
    pub env: Vec<(String, String)>,
    /// The call is stopped after this long.
    pub timeout: Duration,
    /// CPU and memory limits of the shell, from the sandbox's command defaults.
    pub limits: ProcessLimits,
    /// The call's full-output file: stdout and stderr merged, every byte received until the call
    /// returns; closed and never changed after that.
    pub output_path: PathBuf,
    /// Bytes the call's pipes receive after it returned go here (`jobs/<call_id>.log`), rotated
    /// past 10 MB keeping the previous file (at most 20 MB per job).
    pub background_log_path: PathBuf,
}

/// A background job as the launcher reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellJob {
    pub job_id: String,
    pub pid: u32,
    pub command: String,
}

/// How a `bash` call ended.
#[derive(Clone, Debug, Default)]
pub struct ShellCallOutcome {
    /// Exit status of the shell (`None` when it was stopped by the timeout); a negative value is
    /// the signal that ended it.
    pub exit_code: Option<i32>,
    /// The timeout stopped the call's process group.
    pub timed_out: bool,
    /// Jobs of this call that the timeout stopped.
    pub stopped_jobs: Vec<ShellJob>,
    /// Jobs still running when the call returned (started by this call or earlier ones).
    pub running_jobs: Vec<ShellJob>,
    /// Warnings to surface as events, as (code, message): `supervisor_fallback`,
    /// `cleanup_incomplete`.
    pub warnings: Vec<(String, String)>,
}

/// Runs one `bash` call to its end and writes its output to `request.output_path`.
///
/// The job supervisor implements this; [`ProcessGroupLauncher`] is the process-group-only mode.
#[async_trait]
pub trait ShellLauncher: Send + Sync + Debug {
    async fn run(&self, request: ShellCallRequest) -> Result<ShellCallOutcome, String>;
}

/// Variables that carry ish's own model credentials (B.1).
pub const STANDARD_SECRET_VARIABLES: &[&str] = &[
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "AZURE_OPENAI_API_KEY",
    "AZURE_AI_API_KEY",
    "AZURE_AI_KEY",
    "DEEPSEEK_API_KEY",
    "OPENROUTER_API_KEY",
];

/// Variables a non-isolated shell receives (plus the prefixes below).
const ALLOWLIST: &[&str] = &[
    "PATH",
    "PATHEXT",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LANGUAGE",
    "TERM",
    "TZ",
    "TMPDIR",
    "TEMP",
    "TMP",
    "SystemRoot",
    "WINDIR",
    "USERPROFILE",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "VIRTUAL_ENV",
    "PYTHONPATH",
    "PYTHONHOME",
    "PYTHONUSERBASE",
    "PIPX_HOME",
    "PIPX_BIN_DIR",
    "POETRY_HOME",
    "UV_CACHE_DIR",
    "NODE_PATH",
    "NVM_DIR",
    "NVM_BIN",
    "VOLTA_HOME",
    "FNM_DIR",
    "GOPATH",
    "GOROOT",
    "GOBIN",
    "GOFLAGS",
    "GOCACHE",
    "GOMODCACHE",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "JAVA_HOME",
    "MAVEN_HOME",
    "M2_HOME",
    "GRADLE_HOME",
    "GRADLE_USER_HOME",
    "DOTNET_ROOT",
    "DOTNET_ROOT_X64",
    "DOTNET_ROOT_ARM64",
    "DOTNET_CLI_HOME",
    "NUGET_PACKAGES",
    "GEM_HOME",
    "GEM_PATH",
    "BUNDLE_PATH",
    "RBENV_ROOT",
    "PYENV_ROOT",
    "CONDA_PREFIX",
    "CONDA_DEFAULT_ENV",
    "CONDA_EXE",
    "ASDF_DIR",
    "ASDF_DATA_DIR",
    "SDKMAN_DIR",
    "NPM_CONFIG_PREFIX",
    "NPM_CONFIG_CACHE",
    "HOMEBREW_PREFIX",
    "HOMEBREW_CELLAR",
    "HOMEBREW_REPOSITORY",
    "CC",
    "CXX",
    "CFLAGS",
    "CXXFLAGS",
    "LDFLAGS",
    "PKG_CONFIG_PATH",
    "CI",
];
const ALLOWLIST_PREFIXES: &[&str] = &["LC_", "XDG_", "CONDA_"];

/// The environment of a `bash` call. `host` is the process environment, `extra_secret_vars` the
/// variables ish reads secrets from besides the standard provider key variables.
///
/// ish's credentials are always removed: the named variables, and every variable whose value
/// equals the value of any of them (empty values never match). When `isolated`, everything else is
/// passed on; otherwise only the allowlist (PATH, HOME, LANG, TERM, toolchain and virtualenv
/// variables). `DEBIAN_FRONTEND`, `GIT_PAGER` and `PAGER` are always set.
pub fn shell_environment(
    host: &BTreeMap<String, String>,
    isolated: bool,
    extra_secret_vars: &[String],
) -> BTreeMap<String, String> {
    let secret_values: Vec<&String> = STANDARD_SECRET_VARIABLES
        .iter()
        .copied()
        .chain(extra_secret_vars.iter().map(String::as_str))
        .filter_map(|name| host.get(name))
        .filter(|value| !value.is_empty())
        .collect();
    let named = |name: &str| {
        STANDARD_SECRET_VARIABLES.contains(&name) || extra_secret_vars.iter().any(|s| s == name)
    };
    let mut env: BTreeMap<String, String> = host
        .iter()
        .filter(|(name, value)| {
            !named(name) && (value.is_empty() || !secret_values.contains(value))
        })
        .filter(|(name, _)| {
            isolated
                || ALLOWLIST.contains(&name.as_str())
                || ALLOWLIST_PREFIXES
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    env.insert("DEBIAN_FRONTEND".into(), "noninteractive".into());
    env.insert("GIT_PAGER".into(), "cat".into());
    env.insert("PAGER".into(), "cat".into());
    env
}

/// The git identity variables to add when `git` has no identity in `cwd` (B.1): an existing
/// identity (configuration or environment) is kept.
pub fn fallback_git_identity(
    env: &BTreeMap<String, String>,
    cwd: &std::path::Path,
) -> Vec<(String, String)> {
    let configured = |key: &str| -> bool {
        std::process::Command::new("git")
            .args(["config", "--get", key])
            .current_dir(cwd)
            .env_clear()
            .envs(env)
            .stdin(std::process::Stdio::null())
            .output()
            .map(|out| out.status.success() && !out.stdout.iter().all(u8::is_ascii_whitespace))
            .unwrap_or(true) // no git to ask: nothing to set
    };
    let mut set = Vec::new();
    let has = |name: &str| env.get(name).is_some_and(|v| !v.is_empty());
    if !has("GIT_AUTHOR_NAME") && !has("GIT_COMMITTER_NAME") && !configured("user.name") {
        set.push(("GIT_AUTHOR_NAME".into(), "ish".into()));
        set.push(("GIT_COMMITTER_NAME".into(), "ish".into()));
    }
    if !has("GIT_AUTHOR_EMAIL") && !has("GIT_COMMITTER_EMAIL") && !configured("user.email") {
        set.push(("GIT_AUTHOR_EMAIL".into(), "ish@localhost".into()));
        set.push(("GIT_COMMITTER_EMAIL".into(), "ish@localhost".into()));
    }
    set
}

/// The shell program: `ISH_BASH`, else `bash` on PATH, else the usual places.
pub fn resolve_shell() -> PathBuf {
    if let Some(path) = std::env::var_os("ISH_BASH").filter(|v| !v.is_empty()) {
        return PathBuf::from(path);
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            for name in ["bash", "bash.exe"] {
                let candidate = dir.join(name);
                if candidate.is_file() && !is_wsl_launcher(&candidate) {
                    return candidate;
                }
            }
        }
    }
    for candidate in [
        "/bin/bash",
        "/usr/bin/bash",
        "/usr/local/bin/bash",
        "C:\\Program Files\\Git\\bin\\bash.exe",
    ] {
        if std::path::Path::new(candidate).is_file() {
            return PathBuf::from(candidate);
        }
    }
    PathBuf::from("/bin/sh")
}

fn is_wsl_launcher(path: &std::path::Path) -> bool {
    path.to_string_lossy()
        .to_ascii_lowercase()
        .replace('/', "\\")
        .ends_with("\\windows\\system32\\bash.exe")
}

/// The process-group-only launcher: one `bash -c` per call in its own process group, no job
/// tracking. A timeout stops the call's group (SIGTERM, then SIGKILL after 5 s).
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcessGroupLauncher;

#[cfg(unix)]
mod unix_launcher {
    use super::*;
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex};

    #[derive(Default)]
    struct ReaderState {
        returned: bool,
        eof: bool,
    }

    /// Writes the background log, rotating past 10 MB and keeping the previous file.
    struct RotatingLog {
        path: PathBuf,
        file: Option<File>,
        size: u64,
    }

    impl RotatingLog {
        fn write(&mut self, bytes: &[u8]) {
            if self.file.is_none() {
                if let Some(parent) = self.path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                self.file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.path)
                    .ok();
                self.size = self
                    .file
                    .as_ref()
                    .and_then(|f| f.metadata().ok())
                    .map(|m| m.len())
                    .unwrap_or(0);
            }
            if self.size >= BACKGROUND_LOG_ROTATE_BYTES {
                let mut previous = self.path.clone().into_os_string();
                previous.push(".1");
                let _ = std::fs::rename(&self.path, PathBuf::from(previous));
                self.file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.path)
                    .ok();
                self.size = 0;
            }
            if let Some(file) = self.file.as_mut() {
                if file.write_all(bytes).is_ok() {
                    self.size += bytes.len() as u64;
                }
            }
        }
    }

    fn set_nonblocking(fd: i32) {
        // SAFETY: fcntl on a descriptor this function owns.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }

    fn make_pipe() -> Result<(OwnedFd, OwnedFd), String> {
        let mut fds = [0i32; 2];
        // SAFETY: `fds` is a valid two-element array.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(format!(
                "could not create output pipe: {}",
                std::io::Error::last_os_error()
            ));
        }
        for fd in fds {
            // SAFETY: descriptors just created.
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
        // SAFETY: both descriptors are open and owned here.
        Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
    }

    /// Reads the pipe until every writer has closed: into the output file until the call returns,
    /// then into the background log.
    fn reader(
        read_fd: OwnedFd,
        out: File,
        mut log: RotatingLog,
        stop: Arc<AtomicBool>,
        state: Arc<(Mutex<ReaderState>, Condvar)>,
    ) {
        let fd = read_fd.as_raw_fd();
        set_nonblocking(fd);
        let mut buffer = vec![0u8; 64 * 1024];
        let mut out = Some(out);
        let mut returned = false;
        loop {
            let want_return = !returned && stop.load(Ordering::SeqCst);
            if !want_return {
                let mut poll = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: one valid pollfd.
                unsafe { libc::poll(&mut poll, 1, 20) };
            }
            let drained_all;
            loop {
                // SAFETY: reads into a valid buffer from an open descriptor.
                let n = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
                if n > 0 {
                    let chunk = &buffer[..n as usize];
                    if returned {
                        log.write(chunk);
                    } else if let Some(file) = out.as_mut() {
                        let _ = file.write_all(chunk);
                    }
                } else if n == 0 {
                    let (lock, cvar) = &*state;
                    let mut guard = lock.lock().unwrap();
                    guard.eof = true;
                    guard.returned = true;
                    cvar.notify_all();
                    return;
                } else {
                    let error = std::io::Error::last_os_error();
                    if error.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    drained_all = true;
                    break;
                }
            }
            if want_return && drained_all {
                out = None; // closed: never changed after the call returns
                returned = true;
                let (lock, cvar) = &*state;
                lock.lock().unwrap().returned = true;
                cvar.notify_all();
            }
        }
    }

    fn signal_group(pid: u32, signal: i32) {
        if let Ok(pid) = i32::try_from(pid) {
            // SAFETY: the child leads its own process group (process_group(0)).
            unsafe { libc::kill(-pid, signal) };
        }
    }

    struct GroupGuard(Option<u32>);
    impl Drop for GroupGuard {
        fn drop(&mut self) {
            if let Some(pid) = self.0 {
                signal_group(pid, libc::SIGKILL);
            }
        }
    }

    pub(super) async fn run(request: ShellCallRequest) -> Result<ShellCallOutcome, String> {
        if request.command.trim().is_empty() {
            return Err("command must not be empty".into());
        }
        if let Some(parent) = request.output_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("could not create the output folder: {e}"))?;
        }
        let out = File::create(&request.output_path)
            .map_err(|e| format!("could not create the output file: {e}"))?;
        let (read_fd, write_fd) = make_pipe()?;
        let write_fd2 = write_fd
            .try_clone()
            .map_err(|e| format!("could not duplicate the output pipe: {e}"))?;

        let mut process = tokio::process::Command::new(&request.shell);
        process
            .arg("-c")
            .arg(&request.command)
            .current_dir(&request.cwd)
            .env_clear()
            .envs(request.env.iter().map(|(k, v)| (k, v)))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::from(write_fd))
            .stderr(std::process::Stdio::from(write_fd2))
            .kill_on_drop(false);
        {
            use std::os::unix::process::CommandExt;
            process.as_std_mut().process_group(0);
        }
        crate::os_sandbox::configure_process_limits(process.as_std_mut(), request.limits)?;
        crate::os_sandbox::prepare_child_signal();
        let mut child = process
            .spawn()
            .map_err(|e| format!("could not start shell process: {e}"))?;
        // Close the parent's copies of the write ends: the reader sees EOF when the last
        // process holding the pipe exits.
        drop(process);
        let pid = child.id().unwrap_or(0);
        let mut guard = GroupGuard(Some(pid));

        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new((Mutex::new(ReaderState::default()), Condvar::new()));
        let log = RotatingLog {
            path: request.background_log_path.clone(),
            file: None,
            size: 0,
        };
        let reader_thread = {
            let (stop, state) = (stop.clone(), state.clone());
            std::thread::spawn(move || reader(read_fd, out, log, stop, state))
        };

        let mut outcome = ShellCallOutcome::default();
        match tokio::time::timeout(request.timeout, child.wait()).await {
            Ok(Ok(status)) => {
                use std::os::unix::process::ExitStatusExt;
                outcome.exit_code = status.code().or_else(|| status.signal().map(|s| -s));
                guard.0 = None;
            }
            Ok(Err(e)) => return Err(format!("could not wait for shell process: {e}")),
            Err(_) => {
                outcome.timed_out = true;
                signal_group(pid, libc::SIGTERM);
                if tokio::time::timeout(Duration::from_secs(5), child.wait())
                    .await
                    .is_err()
                {
                    signal_group(pid, libc::SIGKILL);
                    let _ = child.wait().await;
                } else {
                    // The shell is gone; stragglers of the group still get the kill.
                    signal_group(pid, libc::SIGKILL);
                }
                guard.0 = None;
            }
        }
        // Everything the pipe holds now belongs to this call; later bytes go to the log.
        stop.store(true, Ordering::SeqCst);
        let state_wait = state.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let (lock, cvar) = &*state_wait;
            let guard = lock.lock().unwrap();
            let _ = cvar
                .wait_timeout_while(guard, Duration::from_secs(10), |s| !s.returned)
                .unwrap();
        })
        .await;
        // Detached: the thread ends when the last writer closes the pipe.
        drop(reader_thread);
        Ok(outcome)
    }
}

#[cfg(unix)]
#[async_trait]
impl ShellLauncher for ProcessGroupLauncher {
    async fn run(&self, request: ShellCallRequest) -> Result<ShellCallOutcome, String> {
        unix_launcher::run(request).await
    }
}

#[cfg(not(unix))]
#[async_trait]
impl ShellLauncher for ProcessGroupLauncher {
    async fn run(&self, request: ShellCallRequest) -> Result<ShellCallOutcome, String> {
        use tokio::io::AsyncReadExt;
        if let Some(parent) = request.output_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("could not create the output folder: {e}"))?;
        }
        let mut process = tokio::process::Command::new(&request.shell);
        process
            .arg("-c")
            .arg(&request.command)
            .current_dir(&request.cwd)
            .env_clear()
            .envs(request.env.iter().map(|(k, v)| (k, v)))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = process
            .spawn()
            .map_err(|e| format!("could not start shell process: {e}"))?;
        let mut stdout = child.stdout.take().ok_or("no stdout")?;
        let mut stderr = child.stderr.take().ok_or("no stderr")?;
        let collect = async {
            let (mut a, mut b) = (Vec::new(), Vec::new());
            let _ = tokio::join!(stdout.read_to_end(&mut a), stderr.read_to_end(&mut b));
            a.extend(b);
            a
        };
        let mut outcome = ShellCallOutcome::default();
        let mut bytes = Vec::new();
        match tokio::time::timeout(request.timeout, async {
            let (status, data) = tokio::join!(child.wait(), collect);
            (status, data)
        })
        .await
        {
            Ok((status, data)) => {
                outcome.exit_code = status.map_err(|e| e.to_string())?.code();
                bytes = data;
            }
            Err(_) => {
                outcome.timed_out = true;
                let _ = child.kill().await;
            }
        }
        std::fs::write(&request.output_path, bytes)
            .map_err(|e| format!("could not write the output file: {e}"))?;
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn credentials_are_removed_by_name_and_by_value() {
        let env = host(&[
            ("PATH", "/bin"),
            ("OPENAI_API_KEY", "sk-one"),
            ("ANTHROPIC_API_KEY", "sk-two"),
            ("COPY_ONE", "sk-one"),
            ("COPY_TWO", "sk-two"),
            ("MY_KEY", "sk-three"),
            ("COPY_THREE", "sk-three"),
            ("EMPTY_A", ""),
            ("OTHER", "keep"),
        ]);
        let shell = shell_environment(&env, true, &["MY_KEY".to_string()]);
        for gone in [
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "COPY_ONE",
            "COPY_TWO",
            "MY_KEY",
            "COPY_THREE",
        ] {
            assert!(!shell.contains_key(gone), "{gone} leaked");
        }
        assert_eq!(shell["OTHER"], "keep");
        assert_eq!(shell["EMPTY_A"], "");
        assert_eq!(shell["DEBIAN_FRONTEND"], "noninteractive");
        assert_eq!(shell["GIT_PAGER"], "cat");
        assert_eq!(shell["PAGER"], "cat");
    }

    #[test]
    fn empty_secret_values_match_nothing() {
        let env = host(&[("OPENAI_API_KEY", ""), ("OTHER", "")]);
        let shell = shell_environment(&env, true, &[]);
        assert_eq!(shell["OTHER"], "");
        assert!(!shell.contains_key("OPENAI_API_KEY"));
    }

    #[test]
    fn a_non_isolated_shell_gets_the_allowlist_only() {
        let env = host(&[
            ("PATH", "/bin"),
            ("HOME", "/h"),
            ("VIRTUAL_ENV", "/v"),
            ("LC_ALL", "C"),
            ("AWS_SECRET_ACCESS_KEY", "x"),
            ("RANDOM_THING", "y"),
        ]);
        let shell = shell_environment(&env, false, &[]);
        assert_eq!(shell["PATH"], "/bin");
        assert_eq!(shell["HOME"], "/h");
        assert_eq!(shell["VIRTUAL_ENV"], "/v");
        assert_eq!(shell["LC_ALL"], "C");
        assert!(!shell.contains_key("AWS_SECRET_ACCESS_KEY"));
        assert!(!shell.contains_key("RANDOM_THING"));
    }
}
