//! The `docker` or `podman` command: finding it and running it.

use super::container::EngineKind;
use crate::own_program::{commands_can_change, own_program_on, NoProgram};
use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
#[derive(Debug)]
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
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let fail = |e: std::io::Error| format!("{name} could not be read: {e}");
        let work = async {
            let feed = async {
                if let (Some(mut stdin), Some(input)) = (stdin, input) {
                    // An engine that ends early closes its end: its status says why.
                    let _ = stdin.write_all(&input).await;
                    let _ = stdin.shutdown().await;
                }
                Ok(())
            };
            let read = |stream: Option<tokio::process::ChildStdout>| async move {
                let mut bytes = Vec::new();
                if let Some(stream) = stream {
                    stream
                        .take(OUTPUT_MAX_BYTES + 1)
                        .read_to_end(&mut bytes)
                        .await
                        .map_err(fail)?;
                }
                // Not waited for any longer: it could not end while nobody reads.
                if bytes.len() as u64 > OUTPUT_MAX_BYTES {
                    return Err(format!("{name} printed more than {OUTPUT_MAX_BYTES} bytes"));
                }
                Ok(bytes)
            };
            let errors = async {
                let mut bytes = Vec::new();
                if let Some(mut stream) = stderr {
                    (&mut stream)
                        .take(ERROR_MAX_BYTES)
                        .read_to_end(&mut bytes)
                        .await
                        .map_err(fail)?;
                    // Read on, so the engine never waits for room.
                    tokio::io::copy(&mut stream, &mut tokio::io::sink())
                        .await
                        .map_err(fail)?;
                }
                Ok(bytes)
            };
            let ((), stdout, stderr) = tokio::try_join!(feed, read(stdout), errors)?;
            let status = child.wait().await.map_err(fail)?;
            Ok::<_, String>((stdout, stderr, status))
        };
        let (stdout, stderr, status) = tokio::time::timeout(timeout, work)
            .await
            .map_err(|_| format!("{name} did not answer within {} s", timeout.as_secs_f64()))??;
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

    /// A command of the engine that prints without end is ended when it printed too much, not when its time is over.
    #[tokio::test]
    async fn what_prints_too_much_is_ended_at_once() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("docker");
        std::fs::write(&program, "#!/bin/sh\necho $$ >\"$1\"\nexec yes\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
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
}
