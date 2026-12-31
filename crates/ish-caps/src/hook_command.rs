//! Runs one command a user configured as a hook: input on stdin, bounded output, a time limit, an environment without
//! ish's credentials, and an end that takes everything the command started with it, except a process that left the
//! hook's process group (`setsid`, a daemon): that one goes on.
//!
//! What a hook's result means is decided by the caller; this only runs it.

use crate::mcp::process::ServerProcess;
use crate::quiet_pipe::QuietPipe;
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

/// The supervisor's quoting of a shell's command line, shared so that both start an MSYS shell the same way.
#[cfg(any(windows, test))]
#[path = "../supervisor/cmdline.rs"]
#[allow(dead_code)]
mod cmdline;

/// Windows: the arguments as they go on the command line of an MSYS or Cygwin program. The standard library quotes
/// only an argument with a space in it, and such a program expands wildcards and braces and removes quotes in an
/// unquoted one.
#[cfg(any(windows, test))]
fn msys_arguments(args: &[String]) -> impl Iterator<Item = String> + '_ {
    args.iter().map(|arg| cmdline::quote(arg, true))
}

/// The most bytes kept of each of the two output streams; the rest is read and dropped.
pub const HOOK_MAX_OUTPUT_BYTES: usize = 64 * 1024;
/// How long the streams may stay open once every process of the hook has ended (one that left the group holds them).
const DRAIN: Duration = Duration::from_millis(500);

/// One run of a hook's command.
#[derive(Clone, Debug)]
pub struct HookCommand<'a> {
    /// The program ([`resolve_program`]), started without a shell.
    pub program: &'a Path,
    /// The name it was given, before links were followed: what it finds as its own name.
    pub name: &'a Path,
    pub args: &'a [String],
    pub cwd: &'a Path,
    /// The whole environment ([`hook_environment`]).
    pub env: &'a BTreeMap<String, String>,
    /// Written to the command's stdin, which is then closed.
    pub input: &'a [u8],
    pub timeout: Duration,
}

/// How the command ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HookEnd {
    /// It exited; `None` when a signal ended it.
    Exited(Option<i32>),
    TimedOut,
    NotStarted(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookRun {
    pub end: HookEnd,
    pub stdout: String,
    pub stderr: String,
    /// Output past the limit was dropped.
    pub truncated: bool,
    pub took: Duration,
}

/// The environment of a hook: what a child of ish gets when it is not isolated (also in an isolated session), without
/// the provider keys (`provider_key_vars` besides the standard ones) and the declared secrets.
pub fn hook_environment(
    provider_key_vars: &[String],
    secret_env_vars: &[String],
) -> BTreeMap<String, String> {
    hook_environment_from(
        &crate::shell::process_environment(),
        provider_key_vars,
        secret_env_vars,
    )
}

/// [`hook_environment`] of a process whose environment is `process`.
pub fn hook_environment_from(
    process: &BTreeMap<String, String>,
    provider_key_vars: &[String],
    secret_env_vars: &[String],
) -> BTreeMap<String, String> {
    let env = crate::shell::child_environment(process, false, provider_key_vars, secret_env_vars);
    // A hook may be a shell that runs a line of its own.
    let mut pairs: Vec<(String, String)> = env.into_iter().collect();
    crate::shell::read_bytes_as_written(&mut pairs);
    pairs.into_iter().collect()
}

/// Whether `name` is looked up on `PATH`, not a path itself.
pub fn is_plain_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['/', '\\', ':']) && name != "." && name != ".."
}

/// The program a plain name stands for on `path` (the value of `PATH`). An entry that is not absolute is left out: it
/// would find a program of whatever folder the session is in.
pub fn resolve_program(name: &str, path: &str) -> Result<PathBuf, String> {
    if !is_plain_name(name) {
        return Err(format!("'{name}' is not the plain name of a program"));
    }
    resolve_program_where(name, std::env::split_paths(path), &mut |_| true)
        .ok_or_else(|| format!("the program '{name}' is not on PATH"))
}

/// The first program `name` in the absolute ones of `entries` that `counts`.
pub(crate) fn resolve_program_where(
    name: &str,
    entries: impl Iterator<Item = PathBuf>,
    counts: &mut dyn FnMut(&Path) -> bool,
) -> Option<PathBuf> {
    let endings: &[&str] = if cfg!(windows) {
        &["", ".exe", ".cmd", ".bat", ".com"]
    } else {
        &[""]
    };
    entries
        .filter(|entry| entry.is_absolute())
        .flat_map(|entry| {
            endings
                .iter()
                .map(move |end| entry.join(format!("{name}{end}")))
        })
        .find(|file| runnable(file) && counts(file))
}

fn runnable(file: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(file) else {
        return false;
    };
    #[cfg(unix)]
    let executable = std::os::unix::fs::PermissionsExt::mode(&metadata.permissions()) & 0o111 != 0;
    // Without an ending it cannot be started there.
    #[cfg(not(unix))]
    let executable = file.extension().is_some();
    metadata.is_file() && executable
}

#[derive(Default)]
struct Kept {
    bytes: Vec<u8>,
    cut: bool,
}

async fn keep(mut stream: impl AsyncRead + Unpin, into: Arc<Mutex<Kept>>) {
    let mut buffer = vec![0u8; 16 * 1024];
    while let Ok(n @ 1..) = stream.read(&mut buffer).await {
        let mut kept = into.lock().unwrap_or_else(|e| e.into_inner());
        let room = HOOK_MAX_OUTPUT_BYTES - kept.bytes.len();
        kept.bytes.extend_from_slice(&buffer[..n.min(room)]);
        kept.cut |= n > room;
    }
}

/// Runs the command to its end or its time limit. Dropping the future ends the command at once.
pub async fn run_hook_command(run: HookCommand<'_>) -> HookRun {
    let started = Instant::now();
    let not_started = |why: String| HookRun {
        end: HookEnd::NotStarted(why),
        stdout: String::new(),
        stderr: String::new(),
        truncated: false,
        took: started.elapsed(),
    };
    let command = || {
        let mut command = tokio::process::Command::new(run.program);
        #[cfg(unix)]
        command.arg0(run.name);
        #[cfg(windows)]
        if crate::jobs::runtime_hold::is_msys(run.program) {
            for argument in msys_arguments(run.args) {
                command.raw_arg(argument);
            }
        } else {
            command.args(run.args);
        }
        #[cfg(not(windows))]
        command.args(run.args);
        command
            .current_dir(run.cwd)
            .env_clear()
            .envs(run.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    };
    crate::os_sandbox::prepare_child_signal();
    let mut busy = 0;
    let mut process = loop {
        match ServerProcess::spawn(command()).await {
            Ok(process) => break process,
            // A program written a moment ago: another child of ish, started in between, holds the open file until it
            // has become its own program.
            Err(error) if error.kind() == ErrorKind::ExecutableFileBusy && busy < 100 => {
                busy += 1;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(error) => return not_started(error.to_string()),
        }
    };
    let child = process.child_mut();
    let (Some(mut stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return not_started("no pipes to the command".into());
    };
    let (out, err) = (Arc::<Mutex<Kept>>::default(), Arc::<Mutex<Kept>>::default());
    // Dropped with this future: no task outlives the call.
    let mut writer = tokio::task::JoinSet::new();
    let input = run.input.to_vec();
    writer.spawn(async move {
        // A command that does not read its input closes the pipe: no error.
        let _ = QuietPipe(&mut stdin).write_all(&input).await;
    });
    let mut readers = tokio::task::JoinSet::new();
    readers.spawn(keep(stdout, out.clone()));
    readers.spawn(keep(stderr, err.clone()));

    let exited = process.wait_leader(run.timeout).await;
    writer.abort_all();
    // Everything it started and left behind ends too, whether it ended in time or not.
    process.terminate().await;
    let end = if exited {
        match process.child_mut().wait().await {
            Ok(status) => HookEnd::Exited(status.code()),
            Err(_) => HookEnd::Exited(None),
        }
    } else {
        HookEnd::TimedOut
    };
    let _ = tokio::time::timeout(DRAIN, async {
        while readers.join_next().await.is_some() {}
    })
    .await;
    readers.abort_all();
    let take = |kept: &Mutex<Kept>| {
        let kept = std::mem::take(&mut *kept.lock().unwrap_or_else(|e| e.into_inner()));
        (String::from_utf8_lossy(&kept.bytes).into_owned(), kept.cut)
    };
    let ((stdout, cut_out), (stderr, cut_err)) = (take(&out), take(&err));
    HookRun {
        end,
        stdout,
        stderr,
        truncated: cut_out || cut_err,
        took: started.elapsed(),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn env() -> BTreeMap<String, String> {
        BTreeMap::from([("PATH".to_string(), "/usr/bin:/bin".to_string())])
    }

    async fn run_with(command: &str, input: &[u8], timeout: f64) -> HookRun {
        run_hook_command(HookCommand {
            program: Path::new("/bin/sh"),
            name: Path::new("/bin/sh"),
            args: &["-c".into(), command.into()],
            cwd: Path::new("/"),
            env: &env(),
            input,
            timeout: Duration::from_secs_f64(timeout),
        })
        .await
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hook_reads_its_input_and_its_output_is_kept_apart() {
        let run = run_with("cat; echo why >&2; exit 3", b"{\"a\":1}", 20.0).await;
        assert_eq!(run.end, HookEnd::Exited(Some(3)));
        assert_eq!(
            (run.stdout.as_str(), run.stderr.as_str()),
            ("{\"a\":1}", "why\n")
        );
        // One that never reads it: more than a pipe holds.
        let run = run_with("exit 0", &vec![b'x'; 1 << 20], 20.0).await;
        assert_eq!(run.end, HookEnd::Exited(Some(0)));
        let run = run_with("kill -9 $$", b"", 20.0).await;
        assert_eq!(run.end, HookEnd::Exited(None));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn output_past_the_limit_is_dropped_and_said() {
        let run = run_with(
            "head -c 1000000 /dev/zero | tr '\\0' x; echo done >&2",
            b"",
            20.0,
        )
        .await;
        assert_eq!(run.end, HookEnd::Exited(Some(0)));
        assert_eq!(run.stdout.len(), HOOK_MAX_OUTPUT_BYTES);
        assert!(run.truncated);
        assert_eq!(run.stderr, "done\n");
    }

    fn alive(pid: &str) -> bool {
        let pid: i32 = pid.trim().parse().unwrap();
        // SAFETY: signal 0 only asks whether the process exists.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    async fn gone(pid: &str) -> bool {
        for _ in 0..200 {
            if !alive(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        false
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hook_ends_at_its_limit_with_all_it_started() {
        // The child ignores the polite signal and holds the output open.
        let run = run_with(
            "sh -c 'trap \"\" TERM; echo $$; while :; do sleep 0.1; done' & wait",
            b"",
            // Long enough for a slow machine to say the child's id first; the child never ends by itself.
            5.0,
        )
        .await;
        assert_eq!(run.end, HookEnd::TimedOut);
        assert!(run.took < Duration::from_secs(60), "{:?}", run.took);
        assert!(gone(&run.stdout).await, "{} still runs", run.stdout);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn what_a_finished_hook_left_running_is_ended() {
        let run = run_with("sleep 300 & echo $!", b"", 20.0).await;
        assert_eq!(run.end, HookEnd::Exited(Some(0)));
        assert!(gone(&run.stdout).await);
        assert!(run.took < Duration::from_secs(15));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_hook_is_ended() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pid");
        let command = format!(
            "echo $$ > '{0}.new'; mv '{0}.new' '{0}'; sleep 300",
            file.display()
        );
        let run = tokio::spawn(async move { run_with(&command, b"", 200.0).await });
        let mut waited = 0;
        while !file.exists() {
            waited += 1;
            assert!(waited < 800, "the hook did not start");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let pid = std::fs::read_to_string(&file).unwrap();
        run.abort();
        assert!(gone(&pid).await);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_command_that_cannot_start_says_so() {
        let run = run_hook_command(HookCommand {
            program: Path::new("/no/such/program"),
            name: Path::new("/no/such/program"),
            args: &[],
            cwd: Path::new("/"),
            env: &env(),
            input: b"",
            timeout: Duration::from_secs(5),
        })
        .await;
        assert!(matches!(run.end, HookEnd::NotStarted(_)));
    }

    /// `PATH=.:bin:/usr/bin` in a cloned repository with a `git` of its own.
    #[test]
    fn a_plain_name_never_finds_a_program_of_the_current_folder() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("mine");
        std::fs::write(&program, "").unwrap();
        let path = |dir: &Path| format!(":.:bin:{}:/usr/bin:/bin", dir.display());
        assert!(resolve_program("mine", &path(dir.path())).is_err());
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(resolve_program("mine", &path(dir.path())), Ok(program));
        let sh = resolve_program("sh", &path(dir.path())).unwrap();
        assert!(sh.is_absolute());
        for name in ["./mine", "a/b", "/bin/sh", "", ".", ".."] {
            assert!(resolve_program(name, &path(dir.path())).is_err(), "{name}");
        }
    }

    #[test]
    fn a_hook_gets_neither_provider_keys_nor_declared_secrets() {
        // Added to a copy of this process's environment: setting them would race the tests that run beside this one.
        let mut process = crate::shell::process_environment();
        process.extend(
            [
                ("ISH_HOOK_TEST_SECRET", "a-declared-secret-value"),
                // An allowed name that carries the secret's value.
                ("XDG_ISH_HOOK_TEST", "x a-declared-secret-value"),
                ("XDG_ISH_HOOK_PLAIN", "plain"),
            ]
            .map(|(name, value)| (name.to_string(), value.to_string())),
        );
        let env = hook_environment_from(&process, &[], &["ISH_HOOK_TEST_SECRET".into()]);
        assert!(!env.values().any(|v| v.contains("a-declared-secret-value")));
        assert_eq!(
            env.get("XDG_ISH_HOOK_PLAIN").map(String::as_str),
            Some("plain")
        );
        assert!(env.contains_key("PATH"));
    }
}

#[cfg(test)]
mod quoting_tests {
    /// Every argument is quoted, one without a space too, and backslashes and quotes stay as they are.
    #[test]
    fn an_msys_shell_is_given_every_argument_quoted() {
        let args = ["-c", "./t*.sh", "echo'$HOME'", "a\\b\"c", ""].map(String::from);
        let quoted: Vec<String> = super::msys_arguments(&args).collect();
        assert_eq!(
            quoted,
            [
                r#""-c""#,
                r#""./t*.sh""#,
                r#""echo'$HOME'""#,
                r#""a\\b\"c""#,
                r#""""#
            ]
        );
    }
}
