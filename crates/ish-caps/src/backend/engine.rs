//! The `docker` or `podman` command: finding it and running it.

use super::container::EngineKind;
use crate::own_program::{commands_can_change, own_program_on, NoProgram};
use crate::quiet_pipe::without_sigpipe;
use parking_lot::Mutex;
use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;

/// The largest file that is brought out of a container.
pub(super) const FILE_MAX_BYTES: u64 = super::separate::READ_FILE_MAX_BYTES;
/// The most a command of the engine may print: such a file with what is said about it.
const OUTPUT_MAX_BYTES: u64 = FILE_MAX_BYTES + 4096;
/// The most that is kept of what it says about an error.
const ERROR_MAX_BYTES: u64 = 64 * 1024;

/// An installed engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Engine {
    pub(super) kind: EngineKind,
    pub(super) program: PathBuf,
}

/// What an engine says about itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Facts {
    /// It runs as a user of the machine, whose ids it maps.
    pub(super) rootless: bool,
    pub(super) cpus: u32,
    /// The system labels files, and containers may open only those with theirs.
    pub(super) selinux: bool,
}

/// How a command of the engine ended.
#[derive(Clone, Debug)]
pub(super) struct Done {
    pub(super) status: i32,
    pub(super) stdout: Vec<u8>,
    pub(super) stderr: String,
}

impl Done {
    pub(super) fn ok(&self) -> bool {
        self.status == 0
    }

    /// What the engine said, in one line for an error.
    pub(super) fn said(&self) -> String {
        let text = self.stderr.trim();
        let text = if text.is_empty() {
            format!("status {}", self.status)
        } else {
            text.lines().map(str::trim).collect::<Vec<_>>().join(" ")
        };
        text.chars().take(1000).collect()
    }

    pub(super) fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).trim().to_string()
    }
}

/// Folders engines are installed in that the `PATH` of a program started from a desktop may lack.
fn usual_folders() -> Vec<PathBuf> {
    let mut folders: Vec<PathBuf> = if cfg!(windows) {
        std::env::var_os("ProgramFiles")
            .filter(|files| !files.is_empty())
            .map(|files| {
                let files = PathBuf::from(files);
                vec![
                    files
                        .join("Docker")
                        .join("Docker")
                        .join("resources")
                        .join("bin"),
                    files.join("RedHat").join("Podman"),
                ]
            })
            .unwrap_or_default()
    } else {
        [
            "/usr/local/bin",
            "/opt/homebrew/bin",
            "/opt/podman/bin",
            "/usr/bin",
        ]
        .map(PathBuf::from)
        .to_vec()
    };
    if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
        folders.push(PathBuf::from(home).join(".docker").join("bin"));
    }
    folders
}

/// How long the output of a command of the engine is still read after its process has ended.
const LEFT_OPEN: Duration = Duration::from_secs(2);

#[cfg(unix)]
type Owned = std::os::fd::OwnedFd;
#[cfg(windows)]
type Owned = std::os::windows::io::OwnedHandle;

/// A pipe of a child process, to be used on a thread of its own: a read on one cannot be called off on Windows, and a
/// runtime that ends waits for the reads on its threads.
fn into_std<P: IntoOwned, S: From<Owned>>(pipe: P) -> std::io::Result<S> {
    pipe.into_owned().map(S::from)
}

trait IntoOwned {
    fn into_owned(self) -> std::io::Result<Owned>;
}

macro_rules! into_owned {
    ($($pipe:ty),*) => {$(
        impl IntoOwned for $pipe {
            fn into_owned(self) -> std::io::Result<Owned> {
                #[cfg(unix)]
                return self.into_owned_fd();
                #[cfg(windows)]
                return self.into_owned_handle();
            }
        }
    )*};
}
into_owned!(
    tokio::process::ChildStdin,
    tokio::process::ChildStdout,
    tokio::process::ChildStderr
);

/// Writes `input` to the command, on a thread of its own.
fn feed(mut stdin: std::process::ChildStdin, input: Vec<u8>) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("ish-engine-input".into())
        // An engine that ends early closes its end: its status says why.
        .spawn(move || {
            let _ = without_sigpipe(&mut stdin, |pipe| std::io::Write::write_all(pipe, &input));
        })
        .map(drop)
}

enum Unread {
    TooMuch(u64),
    Failed(String),
}

impl Unread {
    fn said(self, name: &str) -> String {
        match self {
            Unread::TooMuch(most) => format!("{name} printed more than {most} bytes"),
            Unread::Failed(why) => format!("{name} could not be read: {why}"),
        }
    }
}

/// What a command printed so far, read on a thread of its own.
struct Collected {
    bytes: Arc<Mutex<Vec<u8>>>,
    done: oneshot::Receiver<Result<(), Unread>>,
    open: bool,
}

impl Collected {
    /// Keeps the first `most` bytes. With `bounded`, more than that is an error at once; else the rest is read and
    /// dropped, so the command never waits for room.
    fn start(
        mut stream: impl std::io::Read + Send + 'static,
        most: u64,
        bounded: bool,
    ) -> std::io::Result<Collected> {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let (tell, done) = oneshot::channel();
        let kept = bytes.clone();
        std::thread::Builder::new()
            .name("ish-engine-output".into())
            .spawn(move || {
                let mut chunk = [0u8; 8192];
                let ended = loop {
                    match stream.read(&mut chunk) {
                        Ok(0) => break Ok(()),
                        Ok(n) => {
                            let mut kept = kept.lock();
                            let room = (most as usize).saturating_sub(kept.len());
                            if n > room && bounded {
                                break Err(Unread::TooMuch(most));
                            }
                            kept.extend_from_slice(&chunk[..n.min(room)]);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(e) => break Err(Unread::Failed(e.to_string())),
                    }
                };
                // Nobody listens once the command was given up.
                let _ = tell.send(ended);
            })?;
        Ok(Collected {
            bytes,
            done,
            open: true,
        })
    }

    async fn ended(&mut self) -> Result<(), Unread> {
        let ended = (&mut self.done).await;
        self.open = false;
        ended.unwrap_or_else(|_| Err(Unread::Failed("its reader ended".into())))
    }

    fn take(&self) -> Vec<u8> {
        std::mem::take(&mut self.bytes.lock())
    }
}

impl Engine {
    /// The engine `wanted`, else docker, else podman.
    pub(super) fn find(wanted: Option<EngineKind>) -> Result<Engine, String> {
        let path = std::env::var_os("PATH").unwrap_or_default();
        Self::find_on(wanted, &path, usual_folders())
    }

    /// [`Self::find`] on `path`, a value of `PATH`, and then in `usual`.
    fn find_on(
        wanted: Option<EngineKind>,
        path: &OsStr,
        usual: Vec<PathBuf>,
    ) -> Result<Engine, String> {
        let kinds = match wanted {
            Some(kind) => vec![kind],
            None => vec![EngineKind::Docker, EngineKind::Podman],
        };
        let mut changeable = None;
        for kind in &kinds {
            match own_program_on(kind.name(), path, usual.clone()) {
                Ok(program) => {
                    return Ok(Engine {
                        kind: *kind,
                        program,
                    })
                }
                Err(NoProgram::Missing(_)) => {}
                // The other engine may be installed.
                Err(why) => {
                    changeable.get_or_insert(why);
                }
            }
        }
        if let Some(why) = changeable {
            return Err(format!(
                "a container sandbox needs a container engine: {why}. Nothing was run."
            ));
        }
        let names: Vec<&str> = kinds.iter().map(|kind| kind.name()).collect();
        Err(format!(
            "a container sandbox needs the {} command, and it was not found. Install a container engine, or use another sandbox. Nothing was run.",
            names.join(" or ")
        ))
    }

    /// Whether it still lies where no session's command can change it.
    pub(super) fn is_ours(&self) -> bool {
        !commands_can_change(&self.program)
    }

    /// Asks the engine about itself, which also tells whether it answers.
    pub(super) async fn facts(&self, timeout: Duration) -> Result<Facts, String> {
        let question = match self.kind {
            EngineKind::Docker => "{{.NCPU}} {{json .SecurityOptions}}",
            EngineKind::Podman => {
                "{{.Host.CPUs}} rootless={{.Host.Security.Rootless}} selinux={{.Host.Security.SELinuxEnabled}}"
            }
        };
        let arguments = ["info", "--format", question].map(String::from);
        let done = self.run(&arguments, None, timeout).await?;
        let text = done.text();
        // Some versions end well although the engine behind the command did not answer; it then has no processor.
        let cpus = text
            .split_whitespace()
            .next()
            .and_then(|n| n.parse().ok())
            .filter(|n| *n > 0);
        let (true, Some(cpus)) = (done.ok(), cpus) else {
            return Err(done.said());
        };
        let says = |docker: &str, podman: &str| match self.kind {
            EngineKind::Docker => text.contains(docker),
            EngineKind::Podman => text.contains(podman),
        };
        Ok(Facts {
            rootless: says("name=rootless", "rootless=true"),
            cpus,
            selinux: says("name=selinux", "selinux=true"),
        })
    }

    /// Runs the engine with `arguments`. Dropping the future ends the engine's command, not what it started.
    pub(super) async fn run(
        &self,
        arguments: &[String],
        input: Option<Vec<u8>>,
        timeout: Duration,
    ) -> Result<Done, String> {
        let name = self.kind.name();
        let mut command = tokio::process::Command::new(&self.program);
        command
            .args(arguments)
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        crate::os_sandbox::prepare_child_signal();
        let mut child = command
            .spawn()
            .map_err(|e| format!("{name} could not be started: {e}"))?;
        let fail = |e: std::io::Error| format!("{name} could not be read: {e}");
        if let (Some(stdin), Some(input)) = (child.stdin.take(), input) {
            feed(into_std(stdin).map_err(fail)?, input).map_err(fail)?;
        }
        let mut stdout = match child.stdout.take() {
            Some(stream) => Collected::start(
                into_std::<_, std::process::ChildStdout>(stream).map_err(fail)?,
                OUTPUT_MAX_BYTES,
                true,
            ),
            None => return Err(format!("{name} has no output")),
        }
        .map_err(fail)?;
        let mut stderr = match child.stderr.take() {
            Some(stream) => Collected::start(
                into_std::<_, std::process::ChildStderr>(stream).map_err(fail)?,
                ERROR_MAX_BYTES,
                false,
            ),
            None => return Err(format!("{name} has no output")),
        }
        .map_err(fail)?;
        // The command has ended when its process has. A program it left behind may keep its output open for as long as
        // that runs (on Windows also one that was given no output of its own): what was written by then is its answer.
        let work = async {
            let mut status = None;
            let mut left = None;
            while status.is_none() || stdout.open || stderr.open {
                let over = left.unwrap_or_else(tokio::time::Instant::now);
                tokio::select! {
                    ended = child.wait(), if status.is_none() => {
                        status = Some(ended.map_err(fail)?);
                        left = Some(tokio::time::Instant::now() + LEFT_OPEN);
                    }
                    read = stdout.ended(), if stdout.open => read.map_err(|why| why.said(name))?,
                    read = stderr.ended(), if stderr.open => read.map_err(|why| why.said(name))?,
                    () = tokio::time::sleep_until(over), if left.is_some() => break,
                }
            }
            status.ok_or_else(|| format!("{name} did not end"))
        };
        let status = tokio::time::timeout(timeout, work)
            .await
            .map_err(|_| format!("{name} did not answer within {} s", timeout.as_secs_f64()))??;
        let (stdout, stderr) = (stdout.take(), stderr.take());
        Ok(Done {
            status: status.code().unwrap_or(-1),
            stdout,
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A stand-in for an engine's command, that nobody starts.
    fn planted(folder: &std::path::Path, name: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::create_dir_all(folder).unwrap();
        let program = folder.join(name);
        std::fs::write(&program, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        program
    }

    #[test]
    fn an_engine_where_commands_write_is_not_taken() {
        let dir = tempfile::tempdir().unwrap();
        let root = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
        let (work, system) = (root.join("work"), root.join("system"));
        let theirs = work.join("node_modules/.bin");
        planted(&theirs, "docker");
        planted(&theirs, "podman");
        crate::own_program::commands_write_in(&work);
        let path = std::env::join_paths([&theirs, &PathBuf::from("node_modules/.bin")]).unwrap();
        for wanted in [None, Some(EngineKind::Docker), Some(EngineKind::Podman)] {
            let error = Engine::find_on(wanted, &path, Vec::new()).unwrap_err();
            assert!(error.contains("commands can write"), "{error}");
            assert!(error.ends_with("Nothing was run."), "{error}");
        }
        // One of the machine is found behind them, also the other engine, and in the usual folders.
        let own = planted(&system, "podman");
        let found = Engine::find_on(None, &path, vec![system.clone()]).unwrap();
        assert_eq!((found.kind, &found.program), (EngineKind::Podman, &own));
        assert!(found.is_ours());
        crate::own_program::commands_write_in(&system);
        assert!(!found.is_ours());
        let error = Engine::find_on(None, OsStr::new(""), Vec::new()).unwrap_err();
        assert!(error.contains("was not found"), "{error}");
    }

    /// Writes a program that a test runs. Another process writes it: a program this one holds open for writing,
    /// or that a test starting beside this one inherited, cannot be run ("Text file busy").
    fn installed(program: &std::path::Path, script: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        let text = program.with_extension("text");
        std::fs::write(&text, script).unwrap();
        let mut copy = std::process::Command::new("cp");
        assert!(copy.arg(&text).arg(program).status().unwrap().success());
        std::fs::set_permissions(program, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A command of the engine that prints without end is ended when it printed too much, not when its time is over.
    #[tokio::test]
    async fn what_prints_too_much_is_ended_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("docker");
        installed(&program, "#!/bin/sh\necho $$ >\"$1\"\nexec yes\n");
        let engine = Engine {
            kind: EngineKind::Docker,
            program,
        };
        let pid = dir.path().join("pid");
        let arguments = [pid.to_string_lossy().into_owned()];
        let error = engine
            .run(&arguments, None, Duration::from_secs(600))
            .await
            .unwrap_err();
        assert!(error.contains("printed more than"), "{error}");
        let pid = std::fs::read_to_string(pid).unwrap();
        for _ in 0..200 {
            let state = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", pid.trim()])
                .output()
                .unwrap();
            let state = String::from_utf8_lossy(&state.stdout).trim().to_string();
            if state.is_empty() || state.starts_with('Z') {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("it still runs");
    }

    /// A program the command left behind holds its output open: the command has ended all the same, and nothing waits.
    #[tokio::test]
    async fn a_program_left_behind_does_not_hold_up_the_answer() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("docker");
        installed(
            &program,
            "#!/bin/sh\nsleep 30 &\necho said\necho warned >&2\n",
        );
        let engine = Engine {
            kind: EngineKind::Docker,
            program,
        };
        let done = engine
            .run(&[], None, Duration::from_secs(20))
            .await
            .unwrap();
        assert_eq!(
            (done.text().as_str(), done.said().as_str()),
            ("said", "warned")
        );
        assert!(done.ok());
    }
}
