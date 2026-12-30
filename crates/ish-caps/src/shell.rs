//! The `bash` tool's launch side: the shell's environment, the launcher interface the job
//! supervisor implements, and a process-group-only launcher for tests.

use crate::hook_command::is_plain_name;
use crate::os_sandbox::ProcessLimits;
use crate::own_program::{commands_can_change, own_program, own_program_on};
use async_trait::async_trait;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Default timeout, in seconds, of a `bash` call.
pub const DEFAULT_BASH_TIMEOUT_SECONDS: f64 = 300.0;

/// The longest timeout of a `bash` call, in seconds (one year): a longer one is this one. Far past it, the time the
/// call ends is beyond what the clock can hold.
pub const MAX_BASH_TIMEOUT_SECONDS: f64 = 31_536_000.0;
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
    /// What the shell and everything it starts are confined to; `None`: nothing. A launcher that cannot confine
    /// them says so ([`ShellLauncher::confines`]) and is never given one.
    pub confinement: Option<crate::confine::Confinement>,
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
    /// `cleanup_incomplete`, `output_incomplete`, `cgroup_unavailable`, `memory_limit_unavailable`.
    pub warnings: Vec<(String, String)>,
}

/// Runs one `bash` call to its end and writes its output to `request.output_path`.
///
/// The job supervisor implements this.
#[async_trait]
pub trait ShellLauncher: Send + Sync + Debug {
    async fn run(&self, request: ShellCallRequest) -> Result<ShellCallOutcome, String>;

    /// Whether [`run`](Self::run) applies [`ShellCallRequest::confinement`], or fails when it cannot.
    fn confines(&self) -> bool {
        false
    }
}

/// Variables that carry credentials ish itself reads: the model providers' keys, the
/// control plane's admin key and the tracing exporters' secrets.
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
    "TYPESAFE_API_KEY",
    "JEV_API_KEY",
    "ISH_ADMIN_API_KEY",
    "LANGFUSE_SECRET_KEY",
    "LANGTRACE_API_KEY",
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
    // Certificate bundles (paths, not secrets): what a TLS client in the child trusts.
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "GIT_SSL_CAINFO",
    "PIP_CERT",
    "CARGO_HTTP_CAINFO",
    "AWS_CA_BUNDLE",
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
    // The active conda environment and the conda that manages it, by name: other `CONDA_*`
    // settings (`CONDA_CHANNEL_ALIAS`, `CONDA_PROXY_SERVERS`) can carry a token or a password.
    "CONDA_PREFIX",
    "CONDA_DEFAULT_ENV",
    "CONDA_EXE",
    "CONDA_PYTHON_EXE",
    "CONDA_SHLVL",
    "CONDA_PROMPT_MODIFIER",
    "CONDA_ENVS_PATH",
    "CONDA_PKGS_DIRS",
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
    // Windows: where node, npm, pip and uv keep their per-user state and find the system; a
    // program started through a `.cmd` shim (`npx`, `uvx`) needs them.
    "APPDATA",
    "LOCALAPPDATA",
    "HOMEDRIVE",
    "HOMEPATH",
    "USERNAME",
    "SystemDrive",
    "ComSpec",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "CommonProgramFiles",
    "ALLUSERSPROFILE",
    "PUBLIC",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
    "OS",
    // The locale categories by name (POSIX and glibc's), not every `LC_*`: an `LC_` prefix is the
    // usual way to carry arbitrary variables through ssh's `SendEnv LC_*`.
    "LC_ALL",
    "LC_CTYPE",
    "LC_COLLATE",
    "LC_MESSAGES",
    "LC_MONETARY",
    "LC_NUMERIC",
    "LC_TIME",
    "LC_ADDRESS",
    "LC_IDENTIFICATION",
    "LC_MEASUREMENT",
    "LC_NAME",
    "LC_PAPER",
    "LC_TELEPHONE",
];
const ALLOWLIST_PREFIXES: &[&str] = &["XDG_"];

/// Provider keys shorter than this are not matched by value: no provider key is that short, and
/// a short placeholder (`OPENAI_API_KEY=1` or `=ollama` for a local server) would otherwise remove
/// unrelated variables that happen to hold the same text (`CI=1`, `USER=ollama`). A provider key
/// variable is one of [`STANDARD_SECRET_VARIABLES`] or a name the caller gives as one (`ish code`'s
/// key variable), whoever else names it. The variables themselves are removed whatever their
/// length. A secret of this length or more is also found inside a longer value (a key in a URL's
/// query or userinfo, such as an isolated run's `*_BASE_URL`, in a header string, or with
/// trailing space); a shorter secret the caller declared matches only an equal value, since a
/// short text inside a longer value is too likely to be a coincidence.
const MIN_SECRET_VALUE_CHARS: usize = 16;

/// Whether two environment variable names are the same variable: on Windows names are compared
/// without regard to case (`Path` is `PATH`), elsewhere exactly.
pub(crate) fn same_variable(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// Provider keys ish holds without having read them from the environment (a stored sign-in).
static HELD_KEYS: std::sync::Mutex<BTreeSet<String>> = std::sync::Mutex::new(BTreeSet::new());

/// From now on [`child_environment`] treats `key` as the value of a provider key variable: no
/// child process inherits a variable that holds it. A key stays here until this process ends,
/// after a logout too: its owner removed it from ish, not from the provider, where it still works,
/// and a turn that began before may still use it.
pub fn withhold_provider_key(key: &str) {
    let key = key.trim();
    if key.chars().count() >= MIN_SECRET_VALUE_CHARS {
        HELD_KEYS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key.to_string());
    }
}

/// The environment a child process of ish inherits: the `bash` tool's (see
/// [`shell_environment`]) and a stdio MCP server's. `host` is the process environment,
/// `provider_key_vars` names more provider key variables besides [`STANDARD_SECRET_VARIABLES`],
/// and `extra_secret_vars` the other variables ish reads secrets from.
///
/// ish's credentials are always removed: the named variables, and every variable whose value
/// holds the value of one of them. A provider key variable's value is looked for only from 16
/// characters on (shorter values are placeholders and match nothing); a declared secret's at any
/// length but empty. Secrets of 16 characters or more (surrounding space ignored) are found
/// anywhere in a value; shorter ones only as the whole value. When `isolated`, everything else is passed on; otherwise only the allowlist (PATH,
/// HOME, LANG, the locale categories, TERM, toolchain and virtualenv variables,
/// certificate-bundle paths, and on Windows the profile and system folders). Proxy variables are
/// not on it, since a proxy URL can hold a password. Names compare as the platform compares them
/// (without case on Windows).
pub fn child_environment(
    host: &BTreeMap<String, String>,
    isolated: bool,
    provider_key_vars: &[String],
    extra_secret_vars: &[String],
) -> BTreeMap<String, String> {
    let listed = |list: &[String], name: &str| list.iter().any(|item| same_variable(item, name));
    let provider_key = |name: &str| {
        STANDARD_SECRET_VARIABLES
            .iter()
            .any(|secret| same_variable(secret, name))
            || listed(provider_key_vars, name)
    };
    let named = |name: &str| provider_key(name) || listed(extra_secret_vars, name);
    // The secrets to look for, each with whether only an equal value matches it. The provider
    // key rule is tested first: a provider key variable that is also declared keeps the floor.
    let mut secrets: Vec<(&str, bool)> = Vec::new();
    for (name, value) in host {
        let trimmed = value.trim();
        if trimmed.chars().count() >= MIN_SECRET_VALUE_CHARS {
            if named(name) {
                secrets.push((trimmed, false));
            }
        } else if !provider_key(name) && named(name) && !value.is_empty() {
            secrets.push((value, true));
        }
    }
    let held = HELD_KEYS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    secrets.extend(held.iter().map(|key| (key.as_str(), false)));
    let holds_secret = |value: &str| {
        secrets.iter().any(|(secret, whole)| {
            if *whole {
                value == *secret
            } else {
                value.contains(secret)
            }
        })
    };
    host.iter()
        .filter(|(name, value)| !named(name) && !holds_secret(value))
        .filter(|(name, _)| {
            isolated
                || ALLOWLIST.iter().any(|allowed| same_variable(allowed, name))
                || ALLOWLIST_PREFIXES.iter().any(|prefix| {
                    name.get(..prefix.len())
                        .is_some_and(|start| same_variable(start, prefix))
                })
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// The process environment as text: a variable whose name or value is not Unicode is left out
/// (it cannot be passed on as text, and reading it with [`std::env::vars`] would panic).
pub fn process_environment() -> BTreeMap<String, String> {
    unicode_environment(std::env::vars_os())
}

/// [`process_environment`] over `vars`.
fn unicode_environment(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> BTreeMap<String, String> {
    vars.into_iter()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

/// `env` as a launcher of this process gives it to the shell.
#[cfg(any(test, ish_test_hooks))]
fn shell_variables(env: &[(String, String)]) -> Vec<(String, String)> {
    let mut env = env.to_vec();
    read_bytes_as_written(&mut env);
    env
}

/// The environment of a `bash` call: [`child_environment`], plus `DEBIAN_FRONTEND`, `GIT_PAGER`
/// and `PAGER`, which are always set.
///
/// Never passed on: `CDPATH`, with which `cd sub` goes elsewhere, and `BASH_ENV`, a file `bash` runs first. git is told
/// to take no folder for a bare repository unless it is named (`safe.bareRepository`): the settings of one, which any
/// command can write, name programs git runs. An entry of `PATH` that is empty or not absolute is left out: it finds
/// programs in whatever folder a command runs in. The locale is one in which `bash` reads a line as it was checked
/// ([`read_bytes_as_written`]).
pub fn shell_environment(
    host: &BTreeMap<String, String>,
    isolated: bool,
    provider_key_vars: &[String],
    extra_secret_vars: &[String],
) -> BTreeMap<String, String> {
    let mut env = child_environment(host, isolated, provider_key_vars, extra_secret_vars);
    env.insert("DEBIAN_FRONTEND".into(), "noninteractive".into());
    env.insert("GIT_PAGER".into(), "cat".into());
    env.insert("PAGER".into(), "cat".into());
    env.retain(|name, _| {
        !["CDPATH", "BASH_ENV"]
            .iter()
            .any(|dropped| same_variable(name, dropped))
    });
    for (name, value) in &mut env {
        if same_variable(name, "PATH") {
            keep_absolute_entries(value);
        }
    }
    // After the user's own entries, so that it holds.
    let count = variable(&env, "GIT_CONFIG_COUNT")
        .and_then(|count| count.trim().parse::<u16>().ok())
        .unwrap_or(0);
    // Windows would hand git one of two spellings of the name.
    env.retain(|name, _| !same_variable(name, "GIT_CONFIG_COUNT"));
    let entry = [("KEY", "safe.bareRepository"), ("VALUE", "explicit")];
    for (part, value) in entry {
        env.insert(format!("GIT_CONFIG_{part}_{count}"), value.into());
    }
    env.insert(
        "GIT_CONFIG_COUNT".into(),
        (u32::from(count) + 1).to_string(),
    );
    let mut pairs: Vec<(String, String)> = env.into_iter().collect();
    read_bytes_as_written(&mut pairs);
    pairs.into_iter().collect()
}

/// The locale categories besides `LC_CTYPE`, which `LC_ALL` overrides.
const OTHER_CATEGORIES: [&str; 11] = [
    "LC_COLLATE",
    "LC_MESSAGES",
    "LC_MONETARY",
    "LC_NUMERIC",
    "LC_TIME",
    "LC_ADDRESS",
    "LC_IDENTIFICATION",
    "LC_MEASUREMENT",
    "LC_NAME",
    "LC_PAPER",
    "LC_TELEPHONE",
];

/// Makes a shell that starts with `env` read every byte below 0x80 as itself. In GBK, GB18030, Big5 or Shift-JIS a
/// `\` can be the second byte of a character, so `bash` would split a line otherwise than it was read before it ran
/// ([`crate::command_rule`]). Unless the character set is UTF-8 or that of the `C` locale, it becomes `C`; the other
/// categories stay as they were.
pub(crate) fn read_bytes_as_written<N, V>(env: &mut Vec<(N, V)>)
where
    N: AsRef<std::ffi::OsStr> + for<'a> From<&'a str>,
    V: AsRef<std::ffi::OsStr> + Clone + for<'a> From<&'a str>,
{
    let is = |name: &N, wanted: &str| {
        let name = name.as_ref().to_str();
        name.is_some_and(|name| same_variable(name, wanted))
    };
    // An empty variable counts as unset.
    let value = |wanted: &str| {
        let found = env.iter().rev().find(|(name, _)| is(name, wanted));
        let found = found.map(|(_, value)| value.clone());
        found.filter(|value| !value.as_ref().is_empty())
    };
    let all = value("LC_ALL");
    let chosen = all.clone().or_else(|| value("LC_CTYPE"));
    let Some(chosen) = chosen.or_else(|| value("LANG")) else {
        return;
    };
    if chosen.as_ref().to_str().is_some_and(reads_bytes_as_written) {
        return;
    }
    env.retain(|(name, _)| !is(name, "LC_CTYPE"));
    if let Some(all) = all {
        // `LC_ALL` would override `LC_CTYPE`: what it gave the other categories, `LANG` gives them.
        env.retain(|(name, _)| {
            let overridden = OTHER_CATEGORIES.iter().any(|category| is(name, category));
            !(overridden || is(name, "LC_ALL") || is(name, "LANG"))
        });
        env.push(("LANG".into(), all));
    }
    env.push(("LC_CTYPE".into(), "C".into()));
}

/// Whether the locale `name` has the character set of `C`, or UTF-8.
fn reads_bytes_as_written(name: &str) -> bool {
    let name = name.split('@').next().unwrap_or(name);
    let set = name.rsplit_once('.').map_or(name, |(_, set)| set);
    matches!(name, "C" | "POSIX")
        || set.eq_ignore_ascii_case("utf-8")
        || set.eq_ignore_ascii_case("utf8")
}

/// The value of the variable `name` in `env`, however the system spells it.
fn variable<'a>(env: &'a BTreeMap<String, String>, name: &str) -> Option<&'a String> {
    let found = env.iter().find(|(known, _)| same_variable(known, name));
    found.map(|(_, value)| value)
}

fn keep_absolute_entries(path: &mut String) {
    let entries: Vec<PathBuf> = std::env::split_paths(&*path).collect();
    if entries.iter().all(|entry| entry.is_absolute()) {
        return;
    }
    let kept = entries.iter().filter(|entry| entry.is_absolute());
    let kept = std::env::join_paths(kept).ok();
    // An empty `PATH` is the current folder to a shell.
    *path = kept
        .and_then(|kept| kept.into_string().ok())
        .filter(|kept| !kept.is_empty())
        .unwrap_or_else(|| if cfg!(windows) { "" } else { "/usr/bin:/bin" }.into());
}

/// Longest wait for a `git` call of this module; a `git` that does not
/// answer by then counts as having an identity (nothing is set).
const GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long the answer that nothing must be set is used again for the same folder and environment.
const GIT_IDENTITY_KEPT: std::time::Duration = std::time::Duration::from_secs(300);

/// The environment and folder of a `git config` call, and which of the two names it asked for.
type IdentityQuestion = (BTreeMap<String, String>, PathBuf, bool, bool);

/// The git identity variables to add when `git` has no identity in `cwd`: an existing
/// identity (configuration or environment) is kept. One `git config` call answers both names; it
/// blocks for at most [`GIT_TIMEOUT`]. An answer that leaves nothing to set is kept for
/// [`GIT_IDENTITY_KEPT`]; one that sets something is not, because a command may configure an
/// identity at any time and it must then be used.
pub fn fallback_git_identity(
    env: &BTreeMap<String, String>,
    cwd: &std::path::Path,
) -> Vec<(String, String)> {
    let has = |name: &str| variable(env, name).is_some_and(|v| !v.is_empty());
    let need_name = !has("GIT_AUTHOR_NAME") && !has("GIT_COMMITTER_NAME");
    let need_email = !has("GIT_AUTHOR_EMAIL") && !has("GIT_COMMITTER_EMAIL");
    if !need_name && !need_email {
        return Vec::new();
    }
    static KEPT: parking_lot::Mutex<Vec<(IdentityQuestion, std::time::Instant)>> =
        parking_lot::Mutex::new(Vec::new());
    let question = (env.clone(), cwd.to_path_buf(), need_name, need_email);
    {
        let mut kept = KEPT.lock();
        kept.retain(|(_, at)| at.elapsed() < GIT_IDENTITY_KEPT);
        if kept.iter().any(|(known, _)| *known == question) {
            return Vec::new();
        }
    }
    // No git to ask, or no answer in time: nothing to set.
    let (name, email) = git_identity_keys(env, cwd).unwrap_or((true, true));
    if (name || !need_name) && (email || !need_email) {
        let mut kept = KEPT.lock();
        if kept.len() >= 64 {
            kept.remove(0);
        }
        kept.push((question, std::time::Instant::now()));
        return Vec::new();
    }
    let mut set = Vec::new();
    if need_name && !name {
        set.push(("GIT_AUTHOR_NAME".into(), "ish".into()));
        set.push(("GIT_COMMITTER_NAME".into(), "ish".into()));
    }
    if need_email && !email {
        set.push(("GIT_AUTHOR_EMAIL".into(), "ish@localhost".into()));
        set.push(("GIT_COMMITTER_EMAIL".into(), "ish@localhost".into()));
    }
    set
}

/// Whether git in `cwd` has a non-empty `user.name` and `user.email`; `None` when git cannot be
/// run or does not answer within [`GIT_TIMEOUT`] (it is then ended).
fn git_identity_keys(
    env: &BTreeMap<String, String>,
    cwd: &std::path::Path,
) -> Option<(bool, bool)> {
    let path = variable(env, "PATH")
        .map(String::as_str)
        .unwrap_or_default();
    let git = own_program_on("git", std::ffi::OsStr::new(path), std::iter::empty()).ok()?;
    let mut git = std::process::Command::new(git);
    git.args(["config", "--get-regexp", r"^user\.(name|email)$"])
        .current_dir(cwd)
        .env_clear()
        .envs(env);
    let (status, out) = git_answer(git)?;
    // Exit status 1: neither key is set.
    if !status.success() && status.code() != Some(1) {
        return None;
    }
    let set = |key: &str| {
        out.lines().any(|line| {
            line.split_once(' ')
                .is_some_and(|(k, v)| k.eq_ignore_ascii_case(key) && !v.trim().is_empty())
        })
    };
    Some((set("user.name"), set("user.email")))
}

/// What a `git` command prints and its exit status; `None` when it cannot be run or does not answer within
/// [`GIT_TIMEOUT`] (it is then ended).
fn git_answer(mut git: std::process::Command) -> Option<(std::process::ExitStatus, String)> {
    let mut child = git
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + GIT_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let mut out = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        let _ = std::io::Read::read_to_string(&mut stdout, &mut out);
    }
    Some((status, out))
}

/// The shell program as [`find_shell`] finds it, and `/bin/sh` where it finds none.
pub fn resolve_shell() -> PathBuf {
    find_shell().unwrap_or_else(|_| PathBuf::from("/bin/sh"))
}

/// The shell program, never one that a session's command can have put on PATH: `ISH_BASH`, else `bash` on PATH, else the usual places. On Windows these are Git for
/// Windows (its usual folders, then where `git --exec-path` says it is) and MSYS2; WSL's `bash.exe` is never
/// taken, as it runs in another system. Elsewhere `/bin/sh` serves when there is no bash. The error says what to
/// install or set. May start `git`: call it off the async threads.
pub fn find_shell() -> Result<PathBuf, String> {
    let folders = std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths)
                .map(|dir| dir.to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    let shell = find_shell_with(&ShellLookup {
        windows: cfg!(windows),
        folders,
        variable: &|name| {
            std::env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(|value| value.to_string_lossy().into_owned())
        },
        is_file: &|path| Path::new(path).is_file(),
        changeable: &|path| commands_can_change(Path::new(path)),
        git_exec_path: &git_exec_path,
    })
    .map(PathBuf::from)?;
    // ISH_BASH may be a plain name, and a path from the folder ish was started in.
    if shell.to_str().is_some_and(is_plain_name) {
        return own_program(&shell.to_string_lossy())
            .map_err(|why| format!("no bash was found: ISH_BASH: {why}"));
    }
    std::path::absolute(&shell).map_err(|why| format!("no bash was found: {why}"))
}

/// The folder `git --exec-path` prints, asked once for each PATH.
fn git_exec_path() -> Option<String> {
    type Asked = Option<(Option<std::ffi::OsString>, Option<String>)>;
    static ASKED: std::sync::Mutex<Asked> = std::sync::Mutex::new(None);
    let path = std::env::var_os("PATH");
    let mut asked = ASKED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((_, answer)) = asked.as_ref().filter(|(of, _)| *of == path) {
        return answer.clone();
    }
    let answer = own_program("git")
        .ok()
        .and_then(|git| {
            let mut git = std::process::Command::new(git);
            git.arg("--exec-path");
            git_answer(git)
        })
        .filter(|(status, _)| status.success())
        .map(|(_, out)| out.trim().to_string())
        .filter(|folder| !folder.is_empty());
    *asked = Some((path, answer.clone()));
    answer
}

/// What [`find_shell_with`] looks at.
struct ShellLookup<'a> {
    windows: bool,
    /// The folders of PATH, in order.
    folders: Vec<String>,
    /// A variable of ish's environment that is set and not empty.
    variable: &'a dyn Fn(&str) -> Option<String>,
    is_file: &'a dyn Fn(&str) -> bool,
    /// Whether a session's command can have put the file there.
    changeable: &'a dyn Fn(&str) -> bool,
    git_exec_path: &'a dyn Fn() -> Option<String>,
}

fn find_shell_with(lookup: &ShellLookup<'_>) -> Result<String, String> {
    if let Some(named) = (lookup.variable)("ISH_BASH") {
        // A bare name is looked up on PATH by the caller.
        if named.contains(['/', '\\']) && !(lookup.is_file)(&named) {
            return Err(format!(
                "no bash was found: ISH_BASH names '{named}', which is not a file"
            ));
        }
        return Ok(named);
    }
    let separator = if lookup.windows { '\\' } else { '/' };
    let join = |folder: &str, file: &str| {
        let folder = folder.trim_end_matches(['/', '\\']);
        format!("{folder}{separator}{file}")
    };
    let first = |candidates: Vec<String>| candidates.into_iter().find(|c| (lookup.is_file)(c));
    let names: &[&str] = if lookup.windows {
        &["bash.exe"]
    } else {
        &["bash"]
    };
    let on_path = lookup
        .folders
        .iter()
        .filter(|folder| !folder.is_empty())
        .flat_map(|folder| names.iter().map(|name| join(folder, name)))
        .find(|candidate| {
            (lookup.is_file)(candidate)
                && !is_wsl_launcher(candidate)
                && !(lookup.changeable)(candidate)
        });
    if let Some(found) = on_path {
        return Ok(found);
    }
    if !lookup.windows {
        return first(
            ["/bin/bash", "/usr/bin/bash", "/usr/local/bin/bash", "/bin/sh"]
                .map(String::from)
                .to_vec(),
        )
        .ok_or_else(|| {
            "no bash was found on PATH, in /bin, /usr/bin or /usr/local/bin, and there is no /bin/sh; \
             install bash or set ISH_BASH to its path"
                .to_string()
        });
    }
    let below = |variable: &str, folder: &str| {
        (lookup.variable)(variable).map(|parent| join(&parent, folder))
    };
    // Git for Windows: `bin\bash.exe` starts the shell with its tools on PATH, so it comes first.
    let in_git = |root: &str| {
        [
            join(root, "bin\\bash.exe"),
            join(root, "usr\\bin\\bash.exe"),
        ]
    };
    let git_folders = [
        below("ProgramFiles", "Git"),
        below("ProgramW6432", "Git"),
        below("ProgramFiles(x86)", "Git"),
        below("LOCALAPPDATA", "Programs\\Git"),
        Some("C:\\Program Files\\Git".to_string()),
    ];
    if let Some(found) = first(
        git_folders
            .iter()
            .flatten()
            .flat_map(|r| in_git(r))
            .collect(),
    ) {
        return Ok(found);
    }
    // `<root>\mingw64\libexec\git-core` for a Git in any other folder: its root is one of the folders above.
    if let Some(exec_path) = (lookup.git_exec_path)() {
        let exec_path = exec_path.replace('/', "\\");
        let mut folder = exec_path.trim_end_matches('\\');
        while let Some((parent, _)) = folder.rsplit_once('\\') {
            if parent.is_empty() || parent.ends_with(':') {
                break;
            }
            if let Some(found) = first(in_git(parent).to_vec()) {
                return Ok(found);
            }
            folder = parent;
        }
    }
    let msys2 = [
        below("SystemDrive", "msys64"),
        below("SystemDrive", "msys32"),
        below("SystemDrive", "tools\\msys64"),
        below("USERPROFILE", "scoop\\apps\\msys2\\current"),
        Some("C:\\msys64".to_string()),
    ];
    first(
        msys2
            .iter()
            .flatten()
            .map(|root| join(root, "usr\\bin\\bash.exe"))
            .collect(),
    )
    .ok_or_else(|| {
        "no bash was found on PATH, in Git for Windows or in MSYS2 (WSL's bash.exe is not used); install Git for \
         Windows, or set ISH_BASH to the path of a bash.exe"
            .to_string()
    })
}

/// Whether `path` is one of the programs that start WSL's bash: `System32\bash.exe` and the Store's alias.
fn is_wsl_launcher(path: &str) -> bool {
    let path = path.to_ascii_lowercase().replace('/', "\\");
    path.ends_with("\\windows\\system32\\bash.exe")
        || path.ends_with("\\windows\\sysnative\\bash.exe")
        || path.ends_with("\\microsoft\\windowsapps\\bash.exe")
}

/// Puts the folder of `shell` first on the call's PATH when `shell` is the `usr\bin\bash.exe` of MSYS2 or Git for
/// Windows: started as `bash -c` it does not add the folder that holds its own `ls`, `grep` and `sed`.
pub(crate) fn add_shell_tools(env: &mut BTreeMap<String, String>, shell: &str) {
    let plain = |text: &str| text.replace('/', "\\").to_ascii_lowercase();
    if !plain(shell).ends_with("\\usr\\bin\\bash.exe") {
        return;
    }
    let folder = &shell[..shell.len() - "\\bash.exe".len()];
    let name = env
        .keys()
        .find(|name| name.eq_ignore_ascii_case("PATH"))
        .cloned()
        .unwrap_or_else(|| "PATH".to_string());
    let path = env.entry(name).or_default();
    let there = path.split(';').any(|entry| {
        plain(entry.trim_matches('"')).trim_end_matches('\\') == plain(folder).as_str()
    });
    if !there {
        *path = if path.is_empty() {
            folder.to_string()
        } else {
            format!("{folder};{path}")
        };
    }
}

/// Tests only: the process-group-only launcher, one `bash -c` per call in its own process group, no job
/// tracking. A timeout stops the call's group (SIGTERM, then SIGKILL after 5 s).
#[cfg(any(test, ish_test_hooks))]
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcessGroupLauncher;

#[cfg(all(unix, any(test, ish_test_hooks)))]
mod unix_launcher {
    use super::*;
    use std::fs::File;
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
                    let _ = crate::private::create_dir_all(parent);
                }
                self.file = crate::private::append_file(&self.path).ok();
                self.size = self
                    .file
                    .as_ref()
                    .and_then(|f| f.metadata().ok())
                    .map(|m| m.len())
                    .unwrap_or(0);
            }
            if self.size >= BACKGROUND_LOG_ROTATE_BYTES {
                // Open until the new file is: one of the two always says that the log is still written.
                let _old = self.file.take();
                crate::jobs::output::rotate(&self.path, self.size);
                self.file = crate::private::append_file(&self.path).ok();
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
            // SAFETY: the child leads its own process group.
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
            crate::private::create_dir_all(parent)
                .map_err(|e| format!("could not create the output folder: {e}"))?;
        }
        let out = crate::private::create_file(&request.output_path)
            .map_err(|e| format!("could not create the output file: {e}"))?;
        let (read_fd, write_fd) = make_pipe()?;
        let write_fd2 = write_fd
            .try_clone()
            .map_err(|e| format!("could not duplicate the output pipe: {e}"))?;

        let mut process = tokio::process::Command::from(crate::confine::confined_command(
            request.confinement.as_ref().map(|c| c.policy()),
            &request.shell,
            &["-c".into(), request.command.clone().into()],
            &request.cwd,
        )?);
        process
            .env_clear()
            .envs(shell_variables(&request.env))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::from(write_fd))
            .stderr(std::process::Stdio::from(write_fd2))
            .kill_on_drop(false);
        // A confined command starts in a session of its own, and so in a group of its own too.
        if request.confinement.is_none() {
            use std::os::unix::process::CommandExt;
            process.as_std_mut().process_group(0);
        }
        crate::os_sandbox::configure_process_limits(process.as_std_mut(), request.limits)?;
        crate::os_sandbox::prepare_child_signal();
        let mut child = process.spawn().map_err(|e| {
            crate::confine::start_error(&e)
                .unwrap_or_else(|| format!("could not start shell process: {e}"))
        })?;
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

#[cfg(all(unix, any(test, ish_test_hooks)))]
#[async_trait]
impl ShellLauncher for ProcessGroupLauncher {
    async fn run(&self, request: ShellCallRequest) -> Result<ShellCallOutcome, String> {
        unix_launcher::run(request).await
    }

    fn confines(&self) -> bool {
        true
    }
}

#[cfg(all(not(unix), any(test, ish_test_hooks)))]
#[async_trait]
impl ShellLauncher for ProcessGroupLauncher {
    async fn run(&self, request: ShellCallRequest) -> Result<ShellCallOutcome, String> {
        use tokio::io::AsyncReadExt;
        if let Some(parent) = request.output_path.parent() {
            crate::private::create_dir_all(parent)
                .map_err(|e| format!("could not create the output folder: {e}"))?;
        }
        let mut process = tokio::process::Command::new(&request.shell);
        process
            .arg("-c")
            .arg(&request.command)
            .current_dir(&request.cwd)
            .env_clear()
            .envs(shell_variables(&request.env))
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
                #[cfg(windows)]
                let _held = {
                    let shell = request.shell.clone();
                    tokio::task::spawn_blocking(move || crate::jobs::runtime_hold::hold(&shell))
                        .await
                };
                let _ = child.kill().await;
            }
        }
        crate::private::write(&request.output_path, &bytes)
            .map_err(|e| format!("could not write the output file: {e}"))?;
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shell_gets_no_character_set_in_which_a_backslash_is_part_of_a_character() {
        let after = |given: &[(&str, &str)]| {
            let mut env: Vec<(String, String)> = given
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect();
            super::read_bytes_as_written(&mut env);
            env.sort();
            env
        };
        for kept in [
            &[][..],
            &[("LANG", "en_US.UTF-8"), ("LC_TIME", "zh_CN.GBK")],
            &[("LANG", "zh_CN.GBK"), ("LC_CTYPE", "C.utf8")],
            &[("LANG", "zh_CN.GBK"), ("LC_ALL", "C")],
            &[("LC_CTYPE", "UTF-8"), ("LC_ALL", "")],
            &[("LANG", "de_DE.UTF-8@euro")],
        ] {
            assert_eq!(after(kept), after_sorted(kept), "{kept:?}");
        }
        for (given, wanted) in [
            (
                &[("LANG", "zh_CN.GBK")][..],
                &[("LANG", "zh_CN.GBK"), ("LC_CTYPE", "C")][..],
            ),
            (
                &[("LANG", "en_US.UTF-8"), ("LC_CTYPE", "ja_JP.SJIS")],
                &[("LANG", "en_US.UTF-8"), ("LC_CTYPE", "C")],
            ),
            (
                &[
                    ("LANG", "en_US.UTF-8"),
                    ("LC_ALL", "zh_TW.Big5"),
                    ("LC_TIME", "en_GB.UTF-8"),
                ],
                &[("LANG", "zh_TW.Big5"), ("LC_CTYPE", "C")],
            ),
            (
                &[("LANG", "zh_CN")],
                &[("LANG", "zh_CN"), ("LC_CTYPE", "C")],
            ),
        ] {
            assert_eq!(after(given), after_sorted(wanted), "{given:?}");
        }
    }

    fn after_sorted(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        pairs.sort();
        pairs
    }

    fn host(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn a_held_provider_key_is_removed_by_value_whatever_the_variable_is_called() {
        let key = "held-provider-key-7d1f0a92c4";
        let host = BTreeMap::from([
            ("PATH".to_string(), "/bin".to_string()),
            ("A_COPY".to_string(), format!("Bearer {key}")),
        ]);
        super::withhold_provider_key(&format!(" {key} "));
        let child = super::child_environment(&host, true, &[], &[]);
        assert_eq!(child.keys().collect::<Vec<_>>(), ["PATH"]);
    }

    #[test]
    fn credentials_are_removed_by_name_and_by_value() {
        let env = host(&[
            ("PATH", "/bin"),
            ("OPENAI_API_KEY", "sk-fake-one-0123456789"),
            ("ANTHROPIC_API_KEY", "sk-fake-two-0123456789"),
            ("COPY_ONE", "sk-fake-one-0123456789"),
            ("COPY_TWO", "sk-fake-two-0123456789"),
            ("MY_KEY", "sk-fake-three-0123456789"),
            ("COPY_THREE", "sk-fake-three-0123456789"),
            ("EMPTY_A", ""),
            ("OTHER", "keep"),
        ]);
        let shell = shell_environment(&env, true, &[], &["MY_KEY".to_string()]);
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

    /// A short placeholder in a standard provider key variable matches nothing by value, so
    /// unrelated variables holding the same text stay; the named variables are still removed.
    /// From 16 characters on a value is matched.
    #[test]
    fn short_secret_values_match_nothing() {
        let env = host(&[
            ("OPENAI_API_KEY", "1"),
            ("ANTHROPIC_API_KEY", "ollama"),
            ("DEEPSEEK_API_KEY", "fifteen-chars-x"),
            ("GEMINI_API_KEY", "sixteen-chars-xy"),
            ("CI", "1"),
            ("USER", "ollama"),
            ("TERM", "fifteen-chars-x"),
            ("HOME", "sixteen-chars-xy"),
        ]);
        for isolated in [false, true] {
            let child = child_environment(&env, isolated, &[], &[]);
            for gone in [
                "OPENAI_API_KEY",
                "ANTHROPIC_API_KEY",
                "DEEPSEEK_API_KEY",
                "GEMINI_API_KEY",
                "HOME",
            ] {
                assert!(!child.contains_key(gone), "{gone} leaked: {child:?}");
            }
            assert_eq!(child.get("CI").map(String::as_str), Some("1"), "{child:?}");
            assert_eq!(child.get("USER").map(String::as_str), Some("ollama"));
            assert_eq!(
                child.get("TERM").map(String::as_str),
                Some("fifteen-chars-x")
            );
        }
    }

    /// A variable the caller declared secret is matched by value however short it is: a copy of
    /// it under another name is removed too. An empty declared variable matches nothing.
    #[test]
    fn a_declared_secret_is_matched_by_value_at_any_length() {
        let env = host(&[
            ("DB_PASSWORD", "hunter2"),
            ("PGPASSWORD", "hunter2"),
            ("EMPTY_SECRET", ""),
            ("TERM", ""),
            ("LANG", "C"),
        ]);
        let declared = ["DB_PASSWORD".to_string(), "EMPTY_SECRET".to_string()];
        for isolated in [false, true] {
            let child = child_environment(&env, isolated, &[], &declared);
            for gone in ["DB_PASSWORD", "PGPASSWORD", "EMPTY_SECRET"] {
                assert!(!child.contains_key(gone), "{gone} leaked: {child:?}");
            }
            assert_eq!(child.get("TERM").map(String::as_str), Some(""), "{child:?}");
            assert_eq!(child.get("LANG").map(String::as_str), Some("C"));
        }
    }

    /// A provider key variable keeps the placeholder floor whoever names it: given as one
    /// (`ish code --api-key-env LOCAL_KEY`), or a standard one that is also declared secret.
    #[test]
    fn a_provider_key_variable_keeps_the_floor_whoever_names_it() {
        let env = host(&[
            ("LOCAL_KEY", "ollama"),
            ("OPENAI_API_KEY", "1"),
            ("USER", "ollama"),
            ("CI", "1"),
            ("SHLVL", "1"),
        ]);
        let cases: [(&[String], &[String]); 2] = [
            (&["LOCAL_KEY".to_string()], &[]),
            (&[], &["OPENAI_API_KEY".to_string()]),
        ];
        for (provider_keys, declared) in cases {
            let child = child_environment(&env, true, provider_keys, declared);
            assert!(!child.contains_key("OPENAI_API_KEY"), "{child:?}");
            assert_eq!(
                child.contains_key("LOCAL_KEY"),
                provider_keys.is_empty(),
                "{child:?}"
            );
            for kept in ["USER", "CI", "SHLVL"] {
                assert_eq!(child.get(kept), env.get(kept), "{kept}: {child:?}");
            }
        }
    }

    /// A secret of 16 characters or more is found inside a longer value (a URL, a header, a
    /// PATH-like list, trailing space); a short declared secret only as the whole value.
    #[test]
    fn a_long_secret_is_found_inside_a_value_and_a_short_one_only_whole() {
        let key = "sk-fake-long-0123456789";
        let env = host(&[
            ("OPENAI_API_KEY", key),
            ("MY_TOKEN", " tok-fake-0123456789abc "),
            ("DB_PASSWORD", "hunter2"),
            (
                "OPENAI_BASE_URL",
                "https://gw.example/v1?api-key=sk-fake-long-0123456789",
            ),
            (
                "EXTRA_HEADERS",
                "Authorization: Bearer sk-fake-long-0123456789",
            ),
            ("WITH_SPACE", "sk-fake-long-0123456789 "),
            ("TOKEN_COPY", "x=tok-fake-0123456789abc"),
            ("PATH", "/bin:/opt/sk-fake-long-0123456789/bin"),
            ("PGPASSWORD", "hunter2"),
            ("DATABASE_URL", "postgres://app:hunter2@db/app"),
            ("TOOLS", "/opt/hunter2/bin"),
        ]);
        let declared = ["MY_TOKEN".to_string(), "DB_PASSWORD".to_string()];
        let child = child_environment(&env, true, &[], &declared);
        for gone in [
            "OPENAI_BASE_URL",
            "EXTRA_HEADERS",
            "WITH_SPACE",
            "TOKEN_COPY",
            "PATH",
            "PGPASSWORD",
        ] {
            assert!(!child.contains_key(gone), "{gone} leaked: {child:?}");
        }
        // A short declared secret inside a longer value is not looked for.
        for kept in ["DATABASE_URL", "TOOLS"] {
            assert_eq!(child.get(kept), env.get(kept), "{kept}: {child:?}");
        }
    }

    /// The credentials ish itself reads are removed by name, and by value from 16 characters on.
    #[test]
    fn the_credentials_ish_reads_are_removed() {
        let names = [
            "ISH_ADMIN_API_KEY",
            "LANGFUSE_SECRET_KEY",
            "LANGTRACE_API_KEY",
            "TYPESAFE_API_KEY",
            "JEV_API_KEY",
        ];
        let values: Vec<String> = (0..names.len())
            .map(|index| format!("fake-credential-{index}-0123456789"))
            .collect();
        let mut pairs: Vec<(String, String)> = names
            .iter()
            .zip(&values)
            .map(|(name, value)| (name.to_string(), value.clone()))
            .collect();
        pairs.extend(
            values
                .iter()
                .enumerate()
                .map(|(index, value)| (format!("COPY_{index}"), value.clone())),
        );
        pairs.push(("LANGFUSE_PUBLIC_KEY".into(), "pk-lf-public".into()));
        let env: BTreeMap<String, String> = pairs.into_iter().collect();
        let child = child_environment(&env, true, &[], &[]);
        assert_eq!(
            child.keys().collect::<Vec<_>>(),
            vec!["LANGFUSE_PUBLIC_KEY"],
            "{child:?}"
        );
    }

    /// The locale categories pass by name; another `LC_*` variable does not.
    #[test]
    fn only_the_locale_categories_pass() {
        let env = host(&[
            ("LC_ALL", "C"),
            ("LC_CTYPE", "en_US.UTF-8"),
            ("LC_TELEPHONE", "en_US.UTF-8"),
            ("LC_SMUGGLED_TOKEN", "x"),
        ]);
        let child = child_environment(&env, false, &[], &[]);
        assert_eq!(
            child.keys().collect::<Vec<_>>(),
            vec!["LC_ALL", "LC_CTYPE", "LC_TELEPHONE"]
        );
    }

    /// A variable whose name or value is not Unicode is left out of the process environment
    /// instead of failing the read.
    #[cfg(unix)]
    #[test]
    fn variables_that_are_not_unicode_are_left_out() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let vars = vec![
            (OsString::from("GOOD"), OsString::from("yes")),
            (
                OsString::from("OLDPWD"),
                OsString::from_vec(b"/home/caf\xe9".to_vec()),
            ),
            (OsString::from_vec(b"BAD\xff".to_vec()), OsString::from("x")),
        ];
        let env = unicode_environment(vars);
        assert_eq!(env, host(&[("GOOD", "yes")]));
    }

    /// Only the named conda variables pass the allowlist: other `CONDA_*` settings can carry a
    /// token or a password. Certificate-bundle paths pass; proxy variables do not.
    #[test]
    fn a_non_isolated_child_gets_conda_and_certificate_paths_but_no_proxy() {
        let env = host(&[
            ("CONDA_PREFIX", "/opt/conda/envs/x"),
            ("CONDA_DEFAULT_ENV", "x"),
            ("CONDA_EXE", "/opt/conda/bin/conda"),
            ("CONDA_PYTHON_EXE", "/opt/conda/bin/python"),
            ("CONDA_SHLVL", "1"),
            ("CONDA_PROMPT_MODIFIER", "(x) "),
            ("CONDA_ENVS_PATH", "/opt/envs"),
            ("CONDA_PKGS_DIRS", "/opt/pkgs"),
            ("CONDA_CHANNEL_ALIAS", "https://user:token@conda.example"),
            ("CONDA_PROXY_SERVERS", "http://user:password@proxy:8080"),
            ("CONDA_SOMETHING_ELSE", "y"),
            ("SSL_CERT_FILE", "/etc/ssl/cert.pem"),
            ("SSL_CERT_DIR", "/etc/ssl/certs"),
            ("NODE_EXTRA_CA_CERTS", "/etc/ssl/extra.pem"),
            ("REQUESTS_CA_BUNDLE", "/etc/ssl/bundle.pem"),
            ("CURL_CA_BUNDLE", "/etc/ssl/curl.pem"),
            ("GIT_SSL_CAINFO", "/etc/ssl/git.pem"),
            ("PIP_CERT", "/etc/ssl/pip.pem"),
            ("CARGO_HTTP_CAINFO", "/etc/ssl/cargo.pem"),
            ("AWS_CA_BUNDLE", "/etc/ssl/aws.pem"),
            ("HTTPS_PROXY", "http://user:password@proxy:8080"),
            ("HTTP_PROXY", "http://user:password@proxy:8080"),
            ("https_proxy", "http://user:password@proxy:8080"),
            ("NO_PROXY", "localhost"),
        ]);
        let child = child_environment(&env, false, &[], &[]);
        for kept in [
            "CONDA_PREFIX",
            "CONDA_DEFAULT_ENV",
            "CONDA_EXE",
            "CONDA_PYTHON_EXE",
            "CONDA_SHLVL",
            "CONDA_PROMPT_MODIFIER",
            "CONDA_ENVS_PATH",
            "CONDA_PKGS_DIRS",
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
            "NODE_EXTRA_CA_CERTS",
            "REQUESTS_CA_BUNDLE",
            "CURL_CA_BUNDLE",
            "GIT_SSL_CAINFO",
            "PIP_CERT",
            "CARGO_HTTP_CAINFO",
            "AWS_CA_BUNDLE",
        ] {
            assert_eq!(child.get(kept), env.get(kept), "{kept}: {child:?}");
        }
        for gone in [
            "CONDA_CHANNEL_ALIAS",
            "CONDA_PROXY_SERVERS",
            "CONDA_SOMETHING_ELSE",
            "HTTPS_PROXY",
            "HTTP_PROXY",
            "https_proxy",
            "NO_PROXY",
        ] {
            assert!(!child.contains_key(gone), "{gone} leaked: {child:?}");
        }
    }

    #[test]
    fn a_shell_starts_without_files_and_folders_of_others() {
        let env = host(&[
            ("CDPATH", "/elsewhere"),
            ("BASH_ENV", "/x.sh"),
            ("OTHER", "x"),
        ]);
        let shell = shell_environment(&env, true, &[], &[]);
        assert!(!shell.contains_key("CDPATH") && !shell.contains_key("BASH_ENV"));
        assert_eq!(shell["OTHER"], "x");
        for (count, at) in [(None, 0), (Some("2"), 2), (Some("x"), 0)] {
            let env = host(&[("GIT_CONFIG_COUNT", count.unwrap_or("0"))]);
            let shell = shell_environment(&env, true, &[], &[]);
            assert_eq!(shell["GIT_CONFIG_COUNT"], (at + 1).to_string());
            assert_eq!(
                shell[&format!("GIT_CONFIG_KEY_{at}")],
                "safe.bareRepository"
            );
            assert_eq!(shell[&format!("GIT_CONFIG_VALUE_{at}")], "explicit");
        }
    }

    /// On Windows the two spellings are one variable, and a shell handed both would give git either.
    #[test]
    fn the_count_of_gits_settings_is_found_however_the_system_spells_it() {
        let env = host(&[("Git_Config_Count", "2")]);
        let shell = shell_environment(&env, true, &[], &[]);
        let (at, spellings) = if cfg!(windows) { (2, 1) } else { (0, 2) };
        assert_eq!(
            shell[&format!("GIT_CONFIG_KEY_{at}")],
            "safe.bareRepository"
        );
        assert_eq!(shell["GIT_CONFIG_COUNT"], (at + 1).to_string());
        let counts = shell.keys();
        let counts = counts.filter(|name| name.eq_ignore_ascii_case("GIT_CONFIG_COUNT"));
        assert_eq!(counts.count(), spellings);
    }

    #[cfg(unix)]
    #[test]
    fn a_shell_finds_no_program_in_the_folder_it_runs_in() {
        for (path, wanted) in [
            ("/usr/bin:/a b", "/usr/bin:/a b"),
            (".:/bin:bin:/usr/bin", "/bin:/usr/bin"),
            (":/bin", "/bin"),
            ("/bin:", "/bin"),
            ("/bin::/x", "/bin:/x"),
            (".", "/usr/bin:/bin"),
            ("", "/usr/bin:/bin"),
        ] {
            let shell = shell_environment(&host(&[("PATH", path)]), true, &[], &[]);
            assert_eq!(shell["PATH"], wanted, "{path:?}");
        }
    }

    #[test]
    fn empty_secret_values_match_nothing() {
        let env = host(&[("OPENAI_API_KEY", ""), ("OTHER", "")]);
        let shell = shell_environment(&env, true, &[], &[]);
        assert_eq!(shell["OTHER"], "");
        assert!(!shell.contains_key("OPENAI_API_KEY"));
    }

    #[test]
    fn a_non_isolated_shell_gets_the_allowlist_only() {
        // Entries of `PATH` that are not absolute are left out, and `/bin` is none on Windows.
        let bin = if cfg!(windows) { r"C:\bin" } else { "/bin" };
        let env = host(&[
            ("PATH", bin),
            ("HOME", "/h"),
            ("VIRTUAL_ENV", "/v"),
            ("LC_ALL", "C"),
            ("AWS_SECRET_ACCESS_KEY", "x"),
            ("RANDOM_THING", "y"),
        ]);
        let shell = shell_environment(&env, false, &[], &[]);
        assert_eq!(shell["PATH"], bin);
        assert_eq!(shell["HOME"], "/h");
        assert_eq!(shell["VIRTUAL_ENV"], "/v");
        assert_eq!(shell["LC_ALL"], "C");
        assert!(!shell.contains_key("AWS_SECRET_ACCESS_KEY"));
        assert!(!shell.contains_key("RANDOM_THING"));
    }

    /// What node and Python tools need on Windows passes the allowlist, spelled as Windows spells
    /// it; names compare without case there, credentials included.
    #[test]
    fn a_non_isolated_child_gets_the_windows_profile_variables() {
        let env = host(&[
            ("Path", "C:\\bin"),
            ("PATHEXT", ".COM;.EXE;.BAT;.CMD"),
            ("SystemRoot", "C:\\Windows"),
            ("windir", "C:\\Windows"),
            ("APPDATA", "C:\\Users\\u\\AppData\\Roaming"),
            ("LOCALAPPDATA", "C:\\Users\\u\\AppData\\Local"),
            ("USERPROFILE", "C:\\Users\\u"),
            ("TEMP", "C:\\Temp"),
            ("ComSpec", "C:\\Windows\\system32\\cmd.exe"),
            ("RANDOM_THING", "y"),
        ]);
        let child = child_environment(&env, false, &[], &[]);
        for kept in [
            "PATHEXT",
            "SystemRoot",
            "APPDATA",
            "LOCALAPPDATA",
            "USERPROFILE",
            "TEMP",
            "ComSpec",
        ] {
            assert!(child.contains_key(kept), "{kept} missing: {child:?}");
        }
        assert!(!child.contains_key("RANDOM_THING"));
        assert!(
            !child.contains_key("DEBIAN_FRONTEND"),
            "shell-only additions"
        );
        assert_eq!(child.contains_key("Path"), cfg!(windows), "{child:?}");
        assert_eq!(child.contains_key("windir"), cfg!(windows), "{child:?}");
        let secret = host(&[
            ("Openai_Api_Key", "sk-fake-x-0123456789"),
            ("COPY", "sk-fake-x-0123456789"),
            ("PATH", "/bin"),
        ]);
        let child = child_environment(&secret, true, &[], &[]);
        assert_eq!(
            child.contains_key("Openai_Api_Key"),
            !cfg!(windows),
            "{child:?}"
        );
        assert_eq!(child.contains_key("COPY"), !cfg!(windows), "{child:?}");
    }
}

#[cfg(all(test, unix))]
mod git_identity_tests {
    use super::fallback_git_identity;
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;

    fn fake_git(dir: &std::path::Path, body: &str) -> BTreeMap<String, String> {
        let path = dir.join("git");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        BTreeMap::from([("PATH".to_string(), dir.to_string_lossy().into_owned())])
    }

    #[test]
    fn one_git_call_answers_both_names() {
        let dir = tempfile::tempdir().unwrap();
        let env = fake_git(dir.path(), "echo 'user.name Someone'");
        assert_eq!(
            fallback_git_identity(&env, dir.path()),
            vec![
                ("GIT_AUTHOR_EMAIL".to_string(), "ish@localhost".to_string()),
                (
                    "GIT_COMMITTER_EMAIL".to_string(),
                    "ish@localhost".to_string()
                ),
            ]
        );
        let env = fake_git(dir.path(), "exit 1");
        assert_eq!(fallback_git_identity(&env, dir.path()).len(), 4);
    }

    /// `git` is asked once for both names. An identity it has is not asked for again in the folder;
    /// a missing one is, so an identity configured meanwhile is used.
    #[test]
    fn git_is_asked_once_and_again_only_while_an_identity_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let counted = dir.path().join("calls");
        let calls = || {
            std::fs::read_to_string(&counted)
                .unwrap_or_default()
                .lines()
                .count()
        };
        let count = format!("echo call >> '{}'", counted.display());
        let env = fake_git(dir.path(), &format!("{count}; exit 1"));
        assert_eq!(fallback_git_identity(&env, dir.path()).len(), 4);
        assert_eq!(calls(), 1);
        let configured = "echo 'user.name A'; echo 'user.email a@b'";
        let env = fake_git(dir.path(), &format!("{count}; {configured}"));
        assert!(fallback_git_identity(&env, dir.path()).is_empty());
        assert_eq!(calls(), 2, "a missing identity is looked for again");
        assert!(fallback_git_identity(&env, dir.path()).is_empty());
        assert_eq!(calls(), 2, "a known identity is not");
        let elsewhere = tempfile::tempdir().unwrap();
        assert!(fallback_git_identity(&env, elsewhere.path()).is_empty());
        assert_eq!(calls(), 3, "another folder may have another identity");
    }

    /// A `git` that a command wrote into the sandbox's folder is not asked, with and without confinement; another one
    /// further on is.
    #[test]
    fn a_git_in_the_folder_of_a_sandbox_is_not_asked() {
        for confined in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (work, system) = (dir.path().join("work"), dir.path().join("system"));
            let bin = work.join(".venv/bin");
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::create_dir_all(&system).unwrap();
            let marker = dir.path().join("ran");
            let theirs = fake_git(&bin, &format!("echo x >'{}'; exit 1", marker.display()));
            let mut sandbox = crate::os_sandbox::LocalSandbox::new(&work.to_string_lossy());
            if confined {
                sandbox = sandbox.with_confinement(crate::confine::ConfinementSettings::default());
            }
            assert!(fallback_git_identity(&theirs, sandbox.working_dir()).is_empty());
            fake_git(&system, "echo 'user.name A'");
            let path = format!("{}:.:{}", theirs["PATH"], system.display());
            let env = BTreeMap::from([("PATH".to_string(), path)]);
            assert_eq!(fallback_git_identity(&env, sandbox.working_dir()).len(), 2);
            assert!(!marker.exists());
        }
    }

    /// A `git` that never answers is ended after the time limit and nothing is set.
    #[test]
    fn a_git_that_does_not_answer_is_ended() {
        let dir = tempfile::tempdir().unwrap();
        let env = fake_git(dir.path(), "exec sleep 120");
        let started = std::time::Instant::now();
        assert!(fallback_git_identity(&env, dir.path()).is_empty());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(60),
            "waited {:?}",
            started.elapsed()
        );
    }
}

#[cfg(test)]
mod shell_lookup_tests {
    use super::{add_shell_tools, find_shell_with, ShellLookup};
    use std::collections::BTreeMap;

    /// The shell found on a Windows machine with these PATH folders, variables and files, whose
    /// `git --exec-path` prints `git`.
    fn on_windows(
        folders: &[&str],
        variables: &[(&str, &str)],
        files: &[&str],
        git: Option<&str>,
    ) -> Result<String, String> {
        find_shell_with(&ShellLookup {
            windows: true,
            folders: folders.iter().map(|folder| folder.to_string()).collect(),
            variable: &|name| {
                let found = variables.iter().find(|(known, _)| *known == name);
                found.map(|(_, value)| value.to_string())
            },
            is_file: &|path| files.iter().any(|file| file.eq_ignore_ascii_case(path)),
            changeable: &|_| false,
            git_exec_path: &|| git.map(String::from),
        })
    }

    #[test]
    fn windows_takes_bash_from_path_but_never_wsls() {
        let wsl = [
            r"C:\Windows\System32\bash.exe",
            r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\bash.exe",
        ];
        let folders = [
            r"C:\Windows\System32",
            r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\",
            r"D:\bin",
        ];
        let files = [wsl[0], wsl[1], r"D:\bin\bash.exe"];
        assert_eq!(
            on_windows(&folders, &[], &files, None).unwrap(),
            r"D:\bin\bash.exe"
        );
        assert!(on_windows(&folders, &[], &wsl, None).is_err());
    }

    #[test]
    fn windows_finds_the_bash_of_a_git_in_any_folder_through_git_exec_path() {
        for (git, bash) in [
            (
                "D:/apps/git/mingw64/libexec/git-core",
                r"D:\apps\git\bin\bash.exe",
            ),
            (
                r"D:\apps\git\clangarm64\libexec\git-core\",
                r"D:\apps\git\usr\bin\bash.exe",
            ),
        ] {
            let found = on_windows(&[r"D:\apps\git\cmd"], &[], &[bash], Some(git));
            assert_eq!(found.unwrap(), bash);
        }
    }

    #[test]
    fn windows_looks_in_the_usual_folders_of_git_and_msys2() {
        let variables = [
            ("ProgramFiles", r"E:\Programs"),
            ("LOCALAPPDATA", r"C:\Users\me\AppData\Local"),
            ("SystemDrive", "E:"),
        ];
        for bash in [
            r"E:\Programs\Git\bin\bash.exe",
            r"C:\Users\me\AppData\Local\Programs\Git\bin\bash.exe",
            r"E:\msys64\usr\bin\bash.exe",
            r"C:\msys64\usr\bin\bash.exe",
        ] {
            // An `/usr/lib/git-core` (MSYS2's own git) names no Windows folder.
            let found = on_windows(&[], &variables, &[bash], Some("/usr/lib/git-core"));
            assert_eq!(found.unwrap(), bash);
        }
    }

    #[test]
    fn no_bash_is_said_clearly() {
        let error = on_windows(&[], &[], &[], None).unwrap_err();
        assert!(error.starts_with("no bash was found"), "{error}");
        assert!(error.contains("Git for Windows") && error.contains("MSYS2"));
        assert!(error.contains("ISH_BASH"), "{error}");
        let named = [("ISH_BASH", r"D:\gone\bash.exe")];
        let error = on_windows(&[], &named, &[r"D:\bin\bash.exe"], None).unwrap_err();
        assert!(
            error.contains(r"ISH_BASH names 'D:\gone\bash.exe'"),
            "{error}"
        );
    }

    #[test]
    fn elsewhere_sh_serves_when_there_is_no_bash() {
        let lookup = |files: &'static [&'static str]| {
            find_shell_with(&ShellLookup {
                windows: false,
                folders: vec!["/opt/work".into(), "/opt/bin".into()],
                variable: &|_| None,
                is_file: &|path| files.contains(&path),
                changeable: &|path| path == "/opt/work/bash",
                git_exec_path: &|| panic!("git is not asked"),
            })
        };
        assert_eq!(
            lookup(&["/opt/bin/bash", "/bin/bash"]).unwrap(),
            "/opt/bin/bash"
        );
        // One that a session's command can have put on PATH is passed over.
        assert_eq!(
            lookup(&["/opt/work/bash", "/opt/bin/bash"]).unwrap(),
            "/opt/bin/bash"
        );
        assert_eq!(lookup(&["/opt/work/bash", "/bin/sh"]).unwrap(), "/bin/sh");
        assert_eq!(lookup(&["/bin/bash", "/bin/sh"]).unwrap(), "/bin/bash");
        assert_eq!(lookup(&["/bin/sh"]).unwrap(), "/bin/sh");
        assert!(lookup(&[]).unwrap_err().starts_with("no bash was found"));
    }

    #[test]
    fn the_tools_beside_an_msys_bash_are_on_the_calls_path() {
        let path_after = |shell: &str, path: &str| {
            let mut env = BTreeMap::from([("Path".to_string(), path.to_string())]);
            add_shell_tools(&mut env, shell);
            env["Path"].clone()
        };
        let msys = r"C:\msys64\usr\bin\bash.exe";
        assert_eq!(
            path_after(msys, r"C:\Windows"),
            r"C:\msys64\usr\bin;C:\Windows"
        );
        let present = r"C:\Windows;c:\MSYS64\usr\bin\";
        assert_eq!(path_after(msys, present), present);
        let git = r"C:\Program Files\Git\bin\bash.exe";
        assert_eq!(path_after(git, r"C:\Windows"), r"C:\Windows");
        assert_eq!(path_after("/usr/bin/bash", "/bin"), "/bin");
    }
}
