//! Windows: ending a shell that may still be starting, without breaking the shells that run beside it.
//!
//! The bash of Git for Windows, MSYS2 or Cygwin shares its mount table with every other process of the same
//! installation. The first process that needs it builds it. When that process is ended half-way, the table stays
//! half-built for as long as any other process has it open: each of those waits 15 s for it and then dies
//! (`fatal error - add_item (…) failed`), a command of another call or run included.
//!
//! So a shell that may still be starting is ended only while a second shell of the installation, one that has
//! finished starting, is held: the table is whole by then, and stays so while that shell has it open.
//!
//! Compiled into ish and, as a module of `supervisor/main.rs`, into the job supervisor: `std` only.

use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

/// How long the second shell may take to start. After that the call is ended all the same. It stays well below
/// the 5 s a client waits for the answer to a cancel, which comes after it.
const LIMIT: Duration = Duration::from_millis(2500);
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The second shells, each with its program. A shell ends by itself once this is dropped (its input closes), so also
/// when the process that holds it dies. ish ends none: one that is slow may be building the table.
#[derive(Default)]
pub struct Held(#[allow(dead_code)] Vec<(PathBuf, Option<Shell>)>); // kept, only the tests look

#[allow(dead_code)] // kept, only the tests look at all of it
struct Shell {
    /// Open for as long as the shell is to wait.
    input: Option<ChildStdin>,
    /// Whether the shell said that it has started.
    started: bool,
}

/// Whether the program `image` is in a folder with the runtime an MSYS2 or Cygwin bash loads from there.
pub fn beside_runtime(image: &Path) -> bool {
    image
        .parent()
        .is_some_and(|d| d.join("msys-2.0.dll").is_file() || d.join("cygwin1.dll").is_file())
}

/// Whether `program` splits its command line as MSYS and Cygwin programs do: one beside their runtime, or Git's
/// wrapper shell `bin\\bash.exe`, which hands the line to the shell beside it in `usr\\bin`. Other programs in Git's
/// `bin` folder (`git.exe`) are ordinary Windows programs.
pub fn is_msys(program: &Path) -> bool {
    let shell = program
        .file_stem()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("bash") || name.eq_ignore_ascii_case("sh"));
    let wrapped = program
        .parent()
        .and_then(Path::parent)
        .map(|root| root.join("usr").join("bin").join("bash.exe"));
    beside_runtime(program) || (shell && wrapped.is_some_and(|bash| beside_runtime(&bash)))
}

/// The shell to hold for `program`: the `bash.exe` beside the runtime that `program` loads (which need not be a
/// shell itself) or, when `program` is Git's wrapper `bin\bash.exe`, beside the one its `usr\bin\bash.exe` loads.
/// `None` for a program without such a runtime, or without a `bash.exe` beside it: `program` may be an MCP server
/// or anything one runs, and is never started a second time.
///
/// So what is started is the `bash.exe` of an installation that is in use. It runs with the user's own rights,
/// outside the job of the server or call, and ends when its input closes; a program of that name that is not a
/// shell might stay.
fn runtime_shell(program: &Path) -> Option<PathBuf> {
    let wrapped = || Some(program.parent()?.parent()?.join("usr\\bin\\bash.exe"));
    let loads = [Some(program.to_path_buf()), wrapped()]
        .into_iter()
        .flatten()
        .find(|p| p.is_absolute() && p.is_file() && beside_runtime(p))?;
    let bash = loads.with_file_name("bash.exe");
    bash.is_file().then_some(bash)
}

/// Starts a second shell of the installation `program` is from and returns once it has started. One that cannot
/// be started, or not within [`LIMIT`], holds nothing. Blocks: not for an async worker.
pub fn hold(program: &Path) -> Held {
    hold_all(|| vec![program.to_path_buf()])
}

/// [`hold`] for every installation that one of the programs `look` finds is from. Looks again after holding, for a
/// program started meanwhile, until there is nothing new. One [`LIMIT`] for all: no shell is waited for past it,
/// and none is started after it.
///
/// Tests only (`ISH_SUPERVISOR_TEST_NO_HOLD`): holds nothing, so that a test can be seen failing without it.
pub fn hold_all(mut look: impl FnMut() -> Vec<PathBuf>) -> Held {
    let mut held = Held::default();
    if switched_off() {
        return held;
    }
    let deadline = Instant::now() + LIMIT;
    loop {
        let before = held.0.len();
        for bash in look().iter().filter_map(|p| runtime_shell(p)) {
            let left = deadline.saturating_duration_since(Instant::now());
            // A configured path and the one Windows reports may differ in case.
            let same = |(other, _): &(PathBuf, _)| other.as_os_str().eq_ignore_ascii_case(&bash);
            if !left.is_zero() && !held.0.iter().any(same) {
                let shell = start(&bash, left);
                let started = shell.as_ref().is_some_and(|s| s.started);
                trace(if started { "held" } else { "not held" });
                held.0.push((bash, shell));
            }
        }
        if held.0.len() == before {
            return held;
        }
    }
}

/// Only a build with test hooks can switch the hold off.
fn switched_off() -> bool {
    cfg!(ish_test_hooks) && std::env::var_os("ISH_SUPERVISOR_TEST_NO_HOLD").is_some()
}

/// Called right before processes that may include a starting shell are ended.
pub fn ending() {
    trace("end");
}

/// Tests only (`ISH_SUPERVISOR_TEST_HOLD_TRACE`): adds `line` to that file, so a test can tell that a shell was
/// held before a call was ended.
fn trace(line: &str) {
    #[cfg(ish_test_hooks)]
    if let Some(path) = std::env::var_os("ISH_SUPERVISOR_TEST_HOLD_TRACE") {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path);
        if let Ok(mut file) = file {
            let _ = std::io::Write::write_all(&mut file, format!("{line}\n").as_bytes());
        }
    }
    let _ = line;
}

fn start(shell: &Path, limit: Duration) -> Option<Shell> {
    let mut command = Command::new(shell);
    // Builtins only, and none of the caller's environment (`BASH_ENV`, exported functions): it runs no code of
    // the user's.
    command
        .args(["-c", "echo; read -r _"])
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    let mut child = command.spawn().ok()?;
    let input = child.stdin.take();
    let (said, wait) = std::sync::mpsc::channel();
    // When no thread can be made, `input` closes here, which ends the shell.
    std::thread::Builder::new()
        .spawn(move || {
            // Its newline; a shell that ended without starting closes its output instead.
            let started = child
                .stdout
                .take()
                .is_some_and(|mut out| out.read_exact(&mut [0u8; 1]).is_ok());
            let _ = said.send(started);
            let _ = child.wait();
        })
        .ok()?;
    let started = wait.recv_timeout(limit).unwrap_or(false);
    Some(Shell { input, started })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(path: &str) -> PathBuf {
        let program = PathBuf::from("C:\\Program Files\\Git").join(path);
        assert!(program.is_file() || std::env::var_os("CI").is_none());
        program
    }

    #[test]
    fn the_shell_to_hold_is_the_bash_beside_the_runtime_a_program_loads() {
        let bash = git("usr\\bin\\bash.exe");
        if !bash.is_file() {
            return;
        }
        for program in [
            "usr\\bin\\bash.exe",
            "bin\\bash.exe",
            "usr\\bin\\sh.exe",
            "usr\\bin\\sleep.exe",
        ] {
            assert_eq!(runtime_shell(&git(program)), Some(bash.clone()));
        }
        for other in ["bash.exe", "C:\\Windows\\System32\\cmd.exe"] {
            assert_eq!(runtime_shell(Path::new(other)), None);
        }
    }

    #[test]
    fn a_program_without_a_bash_beside_it_is_not_started_again() {
        let dir = std::env::temp_dir().join(format!("ish-hold-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let server = dir.join("server.exe");
        std::fs::write(&server, "").unwrap();
        std::fs::write(dir.join("msys-2.0.dll"), "").unwrap();
        let without = runtime_shell(&server);
        std::fs::write(dir.join("bash.exe"), "").unwrap();
        let with = runtime_shell(&server);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(without, None);
        assert_eq!(with, Some(dir.join("bash.exe")));
    }

    /// Past the limit nothing more is started: the holds of several installations never add up.
    #[test]
    fn no_shell_is_held_after_the_limit() {
        let bash = git("usr\\bin\\bash.exe");
        if !bash.is_file() {
            return;
        }
        let held = hold_all(|| {
            std::thread::sleep(LIMIT);
            vec![bash.clone()]
        });
        assert!(held.0.is_empty());
    }

    /// One shell for an installation, however its programs are written.
    #[test]
    fn an_installation_is_held_once() {
        let bash = git("usr\\bin\\bash.exe");
        if !bash.is_file() {
            return;
        }
        let upper = PathBuf::from(bash.to_string_lossy().to_uppercase());
        let held = hold_all(|| vec![bash.clone(), git("bin\\bash.exe"), upper.clone()]);
        assert_eq!(held.0.len(), 1);
    }

    /// `start` returns with a shell that said it has started and still runs.
    #[test]
    fn a_held_shell_has_started() {
        let bash = git("usr\\bin\\bash.exe");
        if !bash.is_file() {
            return;
        }
        let shell = start(&bash, Duration::from_secs(60)).expect("a second shell");
        assert!(shell.started, "it never said that it started");
        // A write to a shell that has ended fails.
        std::io::Write::write_all(&mut shell.input.unwrap(), b"x").unwrap();
    }

    /// A program that ends without a word has not started a shell: nothing is taken for held.
    #[test]
    fn a_program_that_exits_at_once_is_not_held() {
        let program = git("usr\\bin\\true.exe");
        if !program.is_file() {
            return;
        }
        let shell = start(&program, Duration::from_secs(60)).expect("it was run");
        assert!(!shell.started);
    }
}
