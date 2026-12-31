//! Containers as sandboxes, against a program that stands in for `docker` and `podman` (`support/stand_in_engine.rs`):
//! what ish asks of an engine, that the tools work through it as they do in a folder of this machine, and that a call
//! fails when the engine does. Whether a real engine keeps a container closed is not shown here.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_caps::backend::{
    ContainerOptions, ContainerPlaces, EngineKind, Sandbox, SeparateSandbox, SeparateSettings,
    SANDBOX_UNAVAILABLE,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Puts a copy of a program where a test runs it. On Unix another process writes it: a program this one holds
/// open for writing, or that a test starting beside this one inherited, cannot be run ("Text file busy").
fn install(from: impl AsRef<std::path::Path>, to: impl AsRef<std::path::Path>) {
    #[cfg(unix)]
    assert!(std::process::Command::new("cp")
        .arg(from.as_ref())
        .arg(to.as_ref())
        .status()
        .unwrap()
        .success());
    #[cfg(not(unix))]
    std::fs::copy(from, to).unwrap();
}

#[tokio::test]
async fn a_timeout_past_the_longest_is_the_longest() {
    let e = Engine::new();
    let sandbox = e.sandbox(|_| {});
    let ran = sandbox.execute("echo hi", Some(1e300)).await.unwrap();
    assert_eq!(ran, ("hi\n".to_string(), Some(0)));
}

struct Engine {
    home: tempfile::TempDir,
    program: PathBuf,
}

impl Engine {
    fn new() -> Engine {
        let home = tempfile::tempdir().unwrap();
        let built = Path::new(env!("CARGO_BIN_EXE_ish-stand-in-engine"));
        let program = home.path().join(if cfg!(windows) {
            "docker.exe"
        } else {
            "docker"
        });
        install(built, &program);
        Engine { home, program }
    }

    /// The processes still running "in" a container.
    #[cfg(unix)]
    fn left(&self) -> String {
        let done = std::process::Command::new(&self.program)
            .arg("left")
            .output()
            .unwrap();
        assert!(done.status.success(), "{done:?}");
        String::from_utf8(done.stdout).unwrap()
    }

    fn set(&self, file: &str, text: &str) {
        std::fs::write(self.home.path().join(file), text).unwrap();
    }

    fn unset(&self, file: &str) {
        std::fs::remove_file(self.home.path().join(file)).unwrap();
    }

    /// The calls so far, each as its arguments.
    fn calls(&self) -> Vec<Vec<String>> {
        std::fs::read_to_string(self.home.path().join("log"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn count(&self, subcommand: &str) -> usize {
        self.calls().iter().filter(|c| c[0] == subcommand).count()
    }

    fn containers(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.home.path().join("containers"))
            .into_iter()
            .flatten()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn sandbox(&self, change: impl FnOnce(&mut ContainerOptions)) -> SeparateSandbox {
        self.sandbox_of(self.program.clone(), change)
    }

    fn sandbox_of(
        &self,
        program: PathBuf,
        change: impl FnOnce(&mut ContainerOptions),
    ) -> SeparateSandbox {
        let mut options = ContainerOptions::new("img:1");
        change(&mut options);
        let places = ContainerPlaces::new(options, &[]).unwrap().with_engine(
            EngineKind::Docker,
            program,
            self.home.path().join("records"),
        );
        let working_dir = places.options().working_dir.clone();
        SeparateSandbox::new(
            Arc::new(places),
            SeparateSettings {
                working_dir,
                default_timeout: None,
                folders: Vec::new(),
            },
        )
        .unwrap()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        for name in self.containers() {
            let _ = std::process::Command::new(&self.program)
                .args(["rm", "--force", "--volumes", &name])
                .status();
        }
    }
}

/// A command that would leave a file on this machine if it ran here.
fn telltale(dir: &Path) -> (String, PathBuf) {
    let file = dir.join("ran-here");
    (format!("echo x > '{}'", file.display()), file)
}

#[tokio::test]
async fn nothing_runs_when_the_engine_does_not_answer() {
    let engine = Engine::new();
    let sandbox = engine.sandbox(|_| {});
    engine.set("down", "");
    let (command, file) = telltale(engine.home.path());
    for _ in 0..2 {
        let error = sandbox.tool_bash(&command, None, None).await.unwrap_err();
        assert_eq!(error.code(), Some(SANDBOX_UNAVAILABLE), "{error}");
        assert!(error.message().contains("Cannot connect"), "{error}");
        assert!(error.message().contains("Nothing was run"), "{error}");
    }
    let error = sandbox.tool_write("a", "b").await.unwrap_err();
    assert_eq!(error.code(), Some(SANDBOX_UNAVAILABLE));
    assert!(!file.exists());
    assert!(engine.calls().iter().all(|call| call[0] == "info"));
}

#[tokio::test]
async fn an_image_or_container_that_does_not_start_runs_nothing() {
    let engine = Engine::new();
    let (command, file) = telltale(engine.home.path());
    for (step, text, told) in [
        ("fail-pull", "manifest unknown", "could not download"),
        ("fail-run", "OCI runtime create failed", "could not start"),
        (
            "warn-run",
            "WARNING: Your kernel does not support PIDs limit capabilities. PIDs limit discarded.",
            "PIDs limit discarded. Set that limit to 0",
        ),
    ] {
        engine.set(step, text);
        let sandbox = engine.sandbox(|_| {});
        let error = sandbox.tool_bash(&command, None, None).await.unwrap_err();
        assert_eq!(error.code(), Some(SANDBOX_UNAVAILABLE), "{error}");
        assert!(error.message().contains(told), "{error}");
        engine.unset(step);
        assert_eq!(engine.containers(), Vec::<String>::new());
    }
    assert!(!file.exists());
    assert_eq!(engine.count("exec"), 0);
}

#[tokio::test]
async fn making_a_sandbox_starts_nothing() {
    let engine = Engine::new();
    let sandbox = engine.sandbox(|_| {});
    assert_eq!(sandbox.resolve("a/../b").unwrap(), "/workspace/b");
    assert!(Sandbox::from(sandbox.clone()).local().is_none());
    assert_eq!(sandbox.close().await, Vec::<String>::new());
    assert!(engine.calls().is_empty());
}

#[cfg(unix)]
mod inside {
    use super::*;
    use ish_caps::backend::{FileError, Mount, Upload, SANDBOX_GONE};
    use ish_caps::file_tools::EditSpec;
    use ish_caps::jobs::with_job_owner;
    use ish_caps::{LocalSandbox, ToolSelection};
    use ish_data_plane::events::SandboxLimit;
    use ish_data_plane::tool_backend::{ToolBackend, ToolCallContext, ToolCallError};
    use serde_json::json;
    use std::time::{Duration, Instant};

    /// `work` as a tool call of session `owner`.
    async fn owned<F: std::future::Future>(owner: &str, work: F) -> F::Output {
        with_job_owner(Some(owner.into()), work).await
    }

    async fn until(what: &str, mut ready: impl FnMut() -> bool) {
        let started = Instant::now();
        while !ready() {
            assert!(started.elapsed() < Duration::from_secs(20), "{what}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn commands_and_files_are_in_the_container() {
        let engine = Engine::new();
        let sandbox = engine.sandbox(|_| {});
        assert_eq!(
            sandbox.tool_bash("pwd; exit 3", None, None).await.unwrap(),
            "/workspace\n[exit code 3]"
        );
        assert_eq!(
            sandbox.tool_write("dir/a.txt", "one\ntwo\n").await.unwrap(),
            "Wrote 8 bytes (2 lines) to dir/a.txt."
        );
        assert_eq!(
            sandbox
                .tool_bash("cat dir/a.txt", None, None)
                .await
                .unwrap(),
            "one\ntwo\n"
        );
        assert!(sandbox.edit_file("dir/a.txt", "two", "three").await.is_ok());
        assert_eq!(
            sandbox
                .tool_bash("cat a.txt", None, Some("dir"))
                .await
                .unwrap(),
            "one\nthree\n"
        );
        assert!(sandbox.delete("dir/a.txt", false).await.is_ok());
        assert_eq!(sandbox.ls("dir").await.unwrap(), "(empty directory)");
        assert_eq!(engine.count("run"), 1);
        assert_eq!(engine.count("pull"), 1);
        assert!(!Path::new("/workspace").exists());
        assert_eq!(sandbox.close().await, Vec::<String>::new());
        assert_eq!(engine.containers(), Vec::<String>::new());
        let error = sandbox.tool_bash("true", None, None).await.unwrap_err();
        assert!(error.message().contains("closed"), "{error}");
        assert_eq!(engine.count("run"), 1);
    }

    #[tokio::test]
    async fn no_variable_of_this_process_is_inside() {
        let engine = Engine::new();
        let sandbox = engine.sandbox(|o| {
            o.environment = [("GREETING".to_string(), "it's $HOME".to_string())].into();
        });
        let text = sandbox
            .tool_bash("env; echo \"$GREETING\"", None, None)
            .await
            .unwrap();
        assert!(text.contains("it's $HOME"), "{text}");
        assert!(text.contains("HOME=/tmp/.ish/home"), "{text}");
        assert!(!text.contains("CARGO"), "{text}");
        // The value travels as input: no process list of this machine shows it.
        assert!(!format!("{:?}", engine.calls()).contains("it's"));
        sandbox.close().await;
    }

    #[tokio::test]
    async fn files_go_in_and_out_as_bytes() {
        let engine = Engine::new();
        let sandbox = engine.sandbox(|_| {});
        let bytes: Vec<u8> = (0..=255u8).cycle().take(300_000).collect();
        let upload = |path: &str, content: &[u8]| Upload {
            path: path.into(),
            content: content.into(),
        };
        let done = sandbox
            .upload_files(vec![
                upload("/workspace/new/b.bin", &bytes),
                upload("relative", b"x"),
                upload("/workspace/new", b"x"),
                upload("/workspace/empty", b""),
            ])
            .await
            .unwrap();
        assert_eq!(
            done,
            [
                Ok(()),
                Err(FileError::InvalidPath),
                Err(FileError::IsDirectory),
                Ok(())
            ]
        );
        let paths = [
            "/workspace/new/b.bin",
            "/workspace/none",
            "/workspace/new",
            "/workspace/empty",
        ];
        let back = sandbox
            .download_files(paths.map(String::from).to_vec())
            .await
            .unwrap();
        assert_eq!(back[0].as_ref().unwrap(), &bytes);
        assert_eq!(back[1], Err(FileError::NotFound));
        assert_eq!(back[2], Err(FileError::IsDirectory));
        assert_eq!(back[3], Ok(Vec::new()));
        sandbox.close().await;
    }

    #[tokio::test]
    async fn a_mounted_folder_is_the_machines() {
        let engine = Engine::new();
        let project = tempfile::tempdir().unwrap();
        let sandbox = engine.sandbox(|o| {
            o.mounts = vec![Mount {
                source: project.path().into(),
                target: "/project".into(),
                writable: true,
            }];
            o.working_dir = "/project".into();
        });
        sandbox.tool_write("a.txt", "x").await.unwrap();
        assert_eq!(
            std::fs::read_to_string(project.path().join("a.txt")).unwrap(),
            "x"
        );
        sandbox.close().await;
        assert!(project.path().join("a.txt").exists());
    }

    /// A sandbox whose one writable mount is `project`, at `/project`.
    fn on_project(engine: &Engine, project: &Path) -> SeparateSandbox {
        engine.sandbox(|o| {
            o.mounts = vec![Mount {
                source: project.into(),
                target: "/project".into(),
                writable: true,
            }];
            o.working_dir = "/project".into();
        })
    }

    fn read_only_targets(engine: &Engine) -> Vec<String> {
        let calls = engine.calls();
        let run = calls.iter().rev().find(|call| call[0] == "run").unwrap();
        let mounts = run.iter().filter(|a| a.starts_with("type=bind"));
        mounts
            .filter(|mount| mount.ends_with(",readonly"))
            .map(|mount| {
                let target = mount.split(",target=").nth(1).unwrap();
                target.trim_end_matches(",readonly").to_string()
            })
            .collect()
    }

    /// `.ish` and the hooks of a repository that are not there are made, so that they can be read-only, and go with
    /// the last container that has them, unless something was put in them.
    #[tokio::test]
    async fn protected_folders_that_are_not_there_are_made_and_go_with_the_last_container() {
        let engine = Engine::new();
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(project.join(".git")).unwrap();
        std::fs::write(project.join(".git/config"), "").unwrap();
        let first = on_project(&engine, &project);
        let second = on_project(&engine, &project);
        first.tool_bash("true", None, None).await.unwrap();
        assert_eq!(
            read_only_targets(&engine),
            [
                "/project/.ish",
                "/project/.git/config",
                "/project/.git/hooks"
            ]
        );
        second.tool_bash("true", None, None).await.unwrap();
        assert_eq!(read_only_targets(&engine).len(), 3);
        let note = first.prompt_note();
        assert!(!note.contains("not kept read-only"), "{note}");
        first.close().await;
        assert!(project.join(".ish").is_dir(), "the other container has it");
        assert!(project.join(".git/hooks").is_dir());
        std::fs::write(project.join(".git/hooks/pre-commit"), "mine").unwrap();
        second.close().await;
        assert!(!project.join(".ish").exists());
        assert!(
            project.join(".git/hooks/pre-commit").exists(),
            "not empty now"
        );
    }

    /// Without a repository there is nothing to keep its hooks in: the limit and the note say so, and a call that
    /// makes a protected name is told of.
    #[tokio::test]
    async fn a_repository_a_command_makes_is_said_to_be_unprotected_and_told_of() {
        let engine = Engine::new();
        let project = tempfile::tempdir().unwrap();
        let sandbox = on_project(&engine, project.path());
        // The limits name both for any writable folder; the note says which holds here and why.
        assert!(sandbox
            .confinement(None)
            .limits
            .contains(&SandboxLimit::GitConfigWritable));
        let note = sandbox.prompt_note();
        assert!(note.contains("no git repository"), "{note}");
        let quiet = sandbox
            .tool_bash("echo hi > a.txt", None, None)
            .await
            .unwrap();
        assert!(!quiet.contains("[warning"), "{quiet}");
        assert_eq!(read_only_targets(&engine), ["/project/.ish"]);
        let made = sandbox
            .tool_bash(
                "mkdir -p .git/hooks && : > .git/hooks/pre-commit",
                None,
                None,
            )
            .await
            .unwrap();
        let hooks = project.path().canonicalize().unwrap().join(".git/hooks");
        let named = format!("made '{}' on the user's machine", hooks.display());
        assert!(made.contains(&named), "{made}");
        let again = sandbox.tool_bash("true", None, None).await.unwrap();
        assert!(!again.contains("[warning"), "{again}");
        // What a file tool's call made is told of with the next answer.
        sandbox.tool_write(".git/config", "x").await.unwrap();
        let next = sandbox.tool_bash("true", None, None).await.unwrap();
        assert!(
            next.contains(".git/config' on the user's machine"),
            "{next}"
        );
        sandbox.close().await;
        assert!(!project.path().join(".ish").exists());
    }

    /// A protected name that is a link is not mounted, since a command can put another thing in its place: it is a
    /// limit of the sandbox.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_protected_name_that_is_a_link_is_said_to_be_open() {
        let engine = Engine::new();
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(project.join(".git/hooks")).unwrap();
        std::fs::write(dir.path().join("elsewhere"), "").unwrap();
        std::os::unix::fs::symlink(dir.path().join("elsewhere"), project.join(".git/config"))
            .unwrap();
        std::os::unix::fs::symlink(dir.path(), project.join(".ish")).unwrap();
        let sandbox = on_project(&engine, &project);
        let note = sandbox.prompt_note();
        assert!(note.contains("no git repository"), "{note}");
        assert!(note.contains("`.ish` is not kept read-only"), "{note}");
        sandbox.tool_bash("true", None, None).await.unwrap();
        assert_eq!(read_only_targets(&engine), ["/project/.git/hooks"]);
        sandbox.close().await;
        assert!(project.join(".ish").is_symlink(), "a link is left alone");
    }

    /// With `mount_workspace` a session works in its folders of the machine, under their own names, and in no others.
    #[tokio::test]
    async fn the_folders_of_a_session_are_mounted_at_their_own_paths() {
        let engine = Engine::new();
        let base = tempfile::tempdir().unwrap();
        let base = base.path().canonicalize().unwrap();
        let folder = |name: &str| {
            let path = base.join(name);
            std::fs::create_dir_all(&path).unwrap();
            path.to_str().unwrap().to_string()
        };
        let (project, inner, notes) = (folder("project"), folder("project/a"), folder("notes"));
        let make = |writable| {
            engine.sandbox(|o| (o.mount_workspace, o.workspace_writable) = (true, writable))
        };
        let sandbox = make(true);
        let targets = |session| -> Vec<String> {
            let mounts = sandbox.mounts(Some(session));
            mounts.into_iter().map(|mount| mount.target).collect()
        };
        assert_eq!(sandbox.session_folder(&project).unwrap(), project);
        for refused in ["relative", "/", base.join("missing").to_str().unwrap()] {
            assert!(sandbox.session_folder(refused).is_err(), "{refused}");
        }

        // Nobody opened this one: nothing runs for it, here or there.
        let error = owned("s", sandbox.tool_bash("pwd", None, None)).await;
        let error = error.unwrap_err();
        assert_eq!(error.code(), Some("sandbox_unavailable"), "{error}");
        assert_eq!(engine.count("run"), 0);

        let folders = [project.clone(), inner, notes.clone()];
        SeparateSandbox::session_opened(std::slice::from_ref(&sandbox), "s", &folders);
        assert_eq!(targets("s"), [notes.clone(), project.clone()]);
        let there = sandbox.clone().with_working_dir(&project).unwrap();
        owned("s", there.tool_write("a.txt", "x")).await.unwrap();
        let written = std::fs::read_to_string(base.join("project/a.txt"));
        assert_eq!(written.unwrap(), "x");
        let about = owned("s", async { there.prompt_note() }).await;
        assert!(about.contains(&format!("`{notes}` is a folder of the user's machine")));
        SeparateSandbox::session_opened(std::slice::from_ref(&sandbox), "other", &[]);
        assert_eq!(targets("other"), Vec::<String>::new());

        // The same folders keep the container; others have another one, which is said once.
        SeparateSandbox::session_opened(std::slice::from_ref(&sandbox), "s", &folders);
        owned("s", there.tool_bash("true", None, None))
            .await
            .unwrap();
        SeparateSandbox::session_opened(std::slice::from_ref(&sandbox), "s", &[notes]);
        let error = owned("s", sandbox.tool_bash("true", None, None)).await;
        assert_eq!(error.unwrap_err().code(), Some(SANDBOX_GONE));
        owned("s", sandbox.tool_bash("true", None, None))
            .await
            .unwrap();
        assert!(sandbox.close_session("s").await.is_empty());
        assert_eq!(engine.containers(), Vec::<String>::new());
        assert!(base.join("project/a.txt").exists());

        let reads = make(false);
        SeparateSandbox::session_opened(std::slice::from_ref(&reads), "s", &[project]);
        assert!(reads.mounts(Some("s")).iter().all(|mount| !mount.writable));
        let options = ContainerOptions {
            mount_workspace: true,
            per_session: false,
            ..ContainerOptions::new("img:1")
        };
        assert!(ContainerPlaces::new(options, &[]).is_err());
    }

    /// A linked worktree needs the git folder of its repository. A folder that only claims to be one gets nothing.
    #[tokio::test]
    async fn a_linked_worktree_brings_the_git_folder_it_shares() {
        let engine = Engine::new();
        let base = tempfile::tempdir().unwrap();
        let base = base.path().canonicalize().unwrap();
        let entry = base.join("main/.git/worktrees/w");
        std::fs::create_dir_all(&entry).unwrap();
        let link = format!("gitdir: {}\n", entry.display());
        for name in ["work", "claims"] {
            std::fs::create_dir(base.join(name)).unwrap();
            std::fs::write(base.join(name).join(".git"), &link).unwrap();
        }
        let back = base.join("work/.git");
        std::fs::write(entry.join("gitdir"), format!("{}\n", back.display())).unwrap();
        let sandbox = engine.sandbox(|o| o.mount_workspace = true);
        let mounted = |name: &str| -> Vec<PathBuf> {
            let folder = base.join(name).to_str().unwrap().to_string();
            SeparateSandbox::session_opened(std::slice::from_ref(&sandbox), "s", &[folder]);
            let mounts = sandbox.mounts(Some("s"));
            mounts.into_iter().map(|mount| mount.source).collect()
        };
        assert_eq!(mounted("work"), [base.join("work"), base.join("main/.git")]);
        assert_eq!(mounted("claims"), [base.join("claims")]);
    }

    #[tokio::test]
    async fn sessions_have_containers_of_their_own() {
        let engine = Engine::new();
        let sandbox = engine.sandbox(|_| {});
        let one = owned("one", sandbox.tool_write("who", "one"));
        let two = owned("two", sandbox.tool_write("who", "two"));
        let (one, two) = tokio::join!(one, two);
        one.unwrap();
        two.unwrap();
        assert_eq!(engine.containers().len(), 2);
        for who in ["one", "two"] {
            let said = owned(who, sandbox.tool_bash("cat who", None, None));
            assert_eq!(said.await.unwrap(), who);
        }
        assert_eq!(engine.count("run"), 2);
        sandbox.close_session("one").await;
        assert_eq!(engine.containers().len(), 1);
        // The closed session hears once that its container is gone, then has a new one.
        let again = || owned("one", sandbox.tool_bash("ls", None, None));
        assert_eq!(again().await.unwrap_err().code(), Some(SANDBOX_GONE));
        assert_eq!(again().await.unwrap(), "");
        sandbox.close().await;
        assert_eq!(engine.containers(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_shared_sandbox_has_one_container() {
        let engine = Engine::new();
        let sandbox = engine.sandbox(|o| o.per_session = false);
        owned("one", sandbox.tool_write("a", "1")).await.unwrap();
        let read = owned("two", sandbox.tool_bash("cat a", None, None));
        assert_eq!(read.await.unwrap(), "1");
        sandbox.close_session("one").await;
        assert_eq!(engine.containers().len(), 1);
        sandbox.close().await;
    }

    #[tokio::test]
    async fn a_later_process_finds_the_sessions_container() {
        let engine = Engine::new();
        let first = engine.sandbox(|_| {});
        owned("s", first.tool_write("a", "kept")).await.unwrap();
        // Work without a session has a container of its own, which goes with the sandbox that made it.
        first.tool_write("a", "x").await.unwrap();
        assert_eq!(engine.containers().len(), 2);
        drop(first);
        until("the container without a session goes", || {
            engine.containers().len() == 1
        })
        .await;
        let second = engine.sandbox(|_| {});
        let read = owned("s", second.tool_bash("cat a", None, None));
        assert_eq!(read.await.unwrap(), "kept");
        // Removed from outside: told once, and never run elsewhere.
        for name in engine.containers() {
            let removed = std::process::Command::new(&engine.program)
                .args(["rm", "--force", &name])
                .status();
            assert!(removed.unwrap().success());
        }
        let ask = || owned("s", second.tool_bash("ls", None, None));
        assert_eq!(ask().await.unwrap_err().code(), Some(SANDBOX_GONE));
        assert_eq!(ask().await.unwrap(), "");
        second.close().await;
    }

    #[tokio::test]
    async fn a_timeout_and_a_cancel_end_the_command_inside() {
        let engine = Engine::new();
        let sandbox = engine.sandbox(|_| {});
        let started = Instant::now();
        let text = sandbox
            .tool_bash("echo $$ >pid; echo before; sleep 60", Some(1.0), None)
            .await
            .unwrap();
        assert!(text.starts_with("before\n[timed out after 1 s"), "{text}");
        assert!(started.elapsed() < Duration::from_secs(15));
        let alive = "kill -0 $(cat pid) 2>/dev/null && echo alive || echo ended";
        assert_eq!(
            sandbox.tool_bash(alive, None, None).await.unwrap(),
            "ended\n"
        );

        let work = sandbox.tool_bash("echo $$ >new && mv new running; sleep 60", None, None);
        // Cancelled (dropped) only once the command says that it runs.
        let runs = async {
            let asked = "test -s running && echo yes || echo no";
            while sandbox.tool_bash(asked, None, None).await.unwrap() != "yes\n" {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::select! {
            ended = work => panic!("the command ended by itself: {ended:?}"),
            seen = tokio::time::timeout(Duration::from_secs(30), runs) => seen.expect("the command never ran"),
        }
        let alive = "kill -0 $(cat running) 2>/dev/null && echo alive || echo ended";
        let cancelled = Instant::now();
        while sandbox.tool_bash(alive, None, None).await.unwrap() != "ended\n" {
            assert!(cancelled.elapsed() < Duration::from_secs(30), "it goes on");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(engine.count("restart"), 0);
        sandbox.close().await;
    }

    /// A file larger than one answer of a container may be is searched like any other, alone or in a folder.
    #[tokio::test]
    async fn grep_searches_a_file_larger_than_one_download() {
        let engine = Engine::new();
        let sandbox = engine.sandbox(|_| {});
        // 700,000 lines of 100 bytes (70 MB, over the 64 MiB brought out at once), then the one that matches.
        sandbox
            .tool_bash(
                "mkdir logs && yes \"$(printf '%099d' 7)\" | head -n 700000 >logs/big && echo needle >>logs/big",
                None,
                None,
            )
            .await
            .unwrap();
        for path in ["logs/big", "logs"] {
            let found = sandbox.tool_grep("needle", path, true).await.unwrap();
            assert_eq!(found, "logs/big:700001: needle", "{path}");
        }
        sandbox.close().await;
    }

    #[tokio::test]
    async fn background_jobs_are_known_and_ended_inside() {
        let engine = Engine::new();
        let sandbox = engine.sandbox(|_| {});
        let text = sandbox
            .tool_bash("sleep 60 & echo $! >pid; echo started", None, None)
            .await
            .unwrap();
        assert!(
            text.starts_with("started\n[still running in the background: pid "),
            "{text}"
        );
        let jobs = sandbox.jobs().jobs().await;
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].log_path, None);
        // A process that ended stays listed, as a zombie, until the first process of its machine takes it in, and
        // `kill -0` still finds it: its state says whether it runs.
        let alive = r#"p=$(cat pid)
if [ -r /proc/self/stat ]; then s=$(cat /proc/$p/stat 2>/dev/null); s=${s##*) }; else s=$(ps -o stat= -p $p); fi
case $s in ''|Z*) echo ended;; *) echo alive;; esac"#;
        assert_eq!(
            sandbox.tool_bash(alive, None, None).await.unwrap(),
            "alive\n"
        );
        sandbox.jobs().end_job(&jobs[0].id).await.unwrap();
        assert_eq!(
            sandbox.tool_bash(alive, None, None).await.unwrap(),
            "ended\n"
        );
        sandbox.close().await;
    }

    /// Another sandbox of the session made the container and is about to start it: it is waited for and never removed.
    #[tokio::test]
    async fn a_container_another_sandbox_is_starting_is_waited_for() {
        let engine = Engine::new();
        engine.set("other-run", "");
        let sandbox = engine.sandbox(|_| {});
        let start = async {
            until("the other one makes it", || engine.containers().len() == 1).await;
            tokio::time::sleep(Duration::from_millis(400)).await;
            let name = engine.containers().remove(0);
            let started = std::process::Command::new(&engine.program)
                .args(["start", &name])
                .status();
            assert!(started.unwrap().success());
        };
        let (read, ()) = tokio::join!(owned("s", sandbox.tool_bash("echo in", None, None)), start);
        assert_eq!(read.unwrap(), "in\n");
        assert_eq!(engine.count("rm"), 0);

        engine.set("other-run", "");
        let (command, file) = telltale(engine.home.path());
        let error = owned("t", sandbox.tool_bash(&command, None, None))
            .await
            .unwrap_err();
        assert_eq!(error.code(), Some(SANDBOX_UNAVAILABLE), "{error}");
        assert!(!file.exists());
        assert_eq!((engine.count("rm"), engine.containers().len()), (0, 2));
        sandbox.close().await;
    }

    /// The engine makes a container it was asked for also when nobody waits for its answer any more.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_close_while_the_container_is_made_leaves_none_behind() {
        let engine = Engine::new();
        let sandbox = engine.sandbox(|_| {});
        engine.set("slow-run", "700");
        let close = async {
            until("it is asked for", || engine.count("run") == 1).await;
            assert_eq!(sandbox.close().await, Vec::<String>::new());
        };
        let call = owned("s", sandbox.tool_bash("echo in", None, None));
        let (read, ()) = tokio::join!(call, close);
        assert!(read.is_err(), "{read:?}");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(engine.containers(), Vec::<String>::new());
    }

    /// A start that is cut short before the container was made ready: the next use makes it ready first.
    #[tokio::test]
    async fn a_start_that_was_cut_short_is_finished_by_the_next_use() {
        let engine = Engine::new();
        let sandbox = engine.sandbox(|_| {});
        engine.set("slow-exec", "20000");
        let cut = tokio::select! {
            _ = owned("s", sandbox.tool_bash("echo in", None, None)) => false,
            () = until("it is made", || engine.count("exec") == 1) => true,
        };
        assert!(cut);
        engine.unset("slow-exec");
        engine.set("shell", "false");
        let ask = || owned("s", sandbox.tool_bash("echo in", None, None));
        let error = ask().await.unwrap_err();
        assert!(error.to_string().contains("has no shell"), "{error}");
        engine.unset("shell");
        assert_eq!(ask().await.unwrap(), "in\n");
        assert_eq!((engine.count("run"), engine.count("rm")), (1, 0));
        sandbox.close().await;
    }

    /// A call dropped while the engine is still making the container: the engine goes on with it, and the close removes
    /// what it made.
    #[tokio::test]
    async fn a_call_dropped_while_the_container_is_made_leaves_none() {
        let engine = Engine::new();
        let sandbox = engine.sandbox(|_| {});
        engine.set("slow-run", "1000");
        tokio::select! {
            _ = owned("s", sandbox.tool_bash("echo in", None, None)) => panic!("not cut short"),
            () = until("it is asked for", || engine.count("run") == 1) => {}
        }
        sandbox.close().await;
        assert_eq!(engine.count("run-answered"), 1);
        assert_eq!(engine.containers(), Vec::<String>::new());
        let calls = engine.calls();
        let at = |name: &str| calls.iter().position(|call| call[0] == name);
        assert!(at("run-answered") < at("rm"), "{calls:?}");
    }

    /// The same when the runtime of the call goes and the sandbox is dropped without its close.
    #[test]
    fn a_sandbox_dropped_with_its_runtime_while_its_container_is_made_leaves_none() {
        let engine = Engine::new();
        let sandbox = engine.sandbox(|_| {});
        engine.set("slow-run", "1000");
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let call = sandbox.clone();
        runtime.spawn(async move { call.tool_bash("echo in", None, None).await });
        runtime.block_on(until("it is asked for", || engine.count("run") == 1));
        drop(runtime);
        drop(sandbox);
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(until("it is removed", || {
                engine.count("run-answered") == 1
                    && engine.count("rm") == 1
                    && engine.containers().is_empty()
            }));
    }

    /// The user of an image may make no folder at its top: the engine puts the working folder there, once, for that user,
    /// and no process runs as root for it.
    #[tokio::test]
    async fn a_working_folder_the_user_cannot_make_is_put_by_the_engine() {
        // SAFETY: the call cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            println!("not run here: root may write everywhere");
            return;
        }
        let engine = Engine::new();
        engine.set("closed-root", "");
        let sandbox = engine.sandbox(|_| {});
        sandbox.tool_write("a", "kept").await.unwrap();
        sandbox.rest_session("none").await;
        let read = sandbox.tool_bash("cat a", None, None).await.unwrap();
        assert_eq!(read, "kept");
        assert_eq!(engine.count("cp"), 1);
        for call in engine.calls().iter().filter(|call| call[0] == "exec") {
            assert!(!call.contains(&"--user".to_string()), "{call:?}");
        }
        let run = engine.calls().into_iter().find(|call| call[0] == "run");
        let run = run.unwrap().join(" ");
        assert!(run.contains("--workdir / "), "{run}");
        sandbox.close().await;
    }

    #[tokio::test]
    async fn a_session_that_never_used_its_sandbox_closes_without_the_engine() {
        let engine = Engine::new();
        engine.set("down", "");
        let sandbox = engine.sandbox(|_| {});
        assert!(sandbox.close_session("s").await.is_empty());
        assert_eq!(engine.count("rm"), 0);
    }

    /// Labels of SELinux are off for a container with mounts, and a client is told.
    #[tokio::test]
    async fn labels_that_are_off_are_named_as_a_limit() {
        use ish_data_plane::events::SandboxLimit;
        for (info, off) in [("name=selinux", true), ("name=seccomp", false)] {
            let engine = Engine::new();
            engine.set("info", &format!("8 [\"{info}\"]"));
            let project = tempfile::tempdir().unwrap();
            let sandbox = engine.sandbox(|o| {
                o.mounts = vec![Mount {
                    source: project.path().into(),
                    target: "/project".into(),
                    writable: false,
                }];
            });
            sandbox.tool_bash("echo", None, None).await.unwrap();
            let limits = sandbox.confinement(None).limits;
            assert_eq!(
                limits,
                vec![SandboxLimit::SelinuxLabelsOff; usize::from(off)]
            );
            sandbox.close().await;
        }
    }

    #[tokio::test]
    async fn a_file_that_is_not_there_is_named_as_in_a_local_folder() {
        let engine = Engine::new();
        let sandbox = engine.sandbox(|_| {});
        let missing = "Error: File 'none' not found.";
        assert_eq!(sandbox.read_file("none", 1, 10).await.unwrap(), missing);
        assert_eq!(sandbox.edit_file("none", "a", "b").await.unwrap(), missing);
        sandbox.close().await;
    }

    /// An edit replaces the file and keeps its mode; one of a file that is written between its read and its replace
    /// writes nothing.
    #[tokio::test]
    async fn an_edit_keeps_the_mode_and_what_others_wrote() {
        use std::os::unix::fs::PermissionsExt;
        let engine = Engine::new();
        let project = tempfile::tempdir().unwrap();
        let sandbox = engine.sandbox(|o| {
            o.mounts = vec![Mount {
                source: project.path().into(),
                target: "/project".into(),
                writable: true,
            }];
            o.working_dir = "/project".into();
        });
        let run = project.path().join("run");
        std::fs::write(&run, "one\n").unwrap();
        std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o751)).unwrap();
        let edit = |old: &str, new: &str| {
            [EditSpec {
                old_string: old.into(),
                new_string: new.into(),
            }]
        };
        sandbox.tool_edit("run", &edit("one", "two")).await.unwrap();
        assert_eq!(std::fs::read_to_string(&run).unwrap(), "two\n");
        let mode = std::fs::metadata(&run).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o751);
        sandbox
            .tool_bash(
                "while :; do echo more >>run; sleep 0.01; done & :",
                None,
                None,
            )
            .await
            .unwrap();
        // The loop may not write while the edit is under way, so the engine adds a line itself in the middle of it.
        engine.set("change-before-put", run.to_str().unwrap());
        let error = sandbox.tool_edit("run", &edit("two", "three")).await;
        assert!(
            !engine.home.path().join("change-before-put").exists(),
            "nothing was written during the edit"
        );
        let error = error.unwrap_err().to_string();
        assert!(error.contains("was changed by something else"), "{error}");
        assert!(std::fs::read_to_string(&run)
            .unwrap()
            .starts_with("two\nmore\n"));
        assert!(!engine.left().is_empty(), "the loop runs until the close");
        sandbox.close().await;
        assert_eq!(engine.left(), "", "the loop outlived its container");
    }

    #[tokio::test]
    async fn an_idle_container_stops_and_comes_back_with_its_files() {
        let engine = Engine::new();
        let sandbox = engine.sandbox(|o| o.idle_timeout = Duration::from_secs(2));
        sandbox.tool_write("a", "kept").await.unwrap();
        // A background job keeps it up.
        sandbox.tool_bash("sleep 5 &", None, None).await.unwrap();
        let folder = engine
            .home
            .path()
            .join("containers")
            .join(&engine.containers()[0]);
        let running = || {
            let pid = std::fs::read_to_string(folder.join("pid")).unwrap_or_default();
            let asked = std::process::Command::new("kill")
                .args(["-0", pid.trim()])
                .output();
            // It may have ended and not be taken in yet.
            let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid.trim()));
            let zombie =
                stat.is_ok_and(|s| s.rsplit_once(") ").is_some_and(|x| x.1.starts_with('Z')));
            asked.unwrap().status.success() && !zombie
        };
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(running());
        until("the container stops", || !running()).await;
        assert_eq!(
            sandbox.tool_bash("cat a", None, None).await.unwrap(),
            "kept"
        );
        assert_eq!(engine.count("run"), 1);
        assert_eq!(engine.count("start"), 1);
        sandbox.close().await;
    }

    /// A background job outlives the process that started it: the container it runs in is not idle while it does.
    #[tokio::test]
    async fn a_left_container_with_a_live_job_is_not_removed() {
        let engine = Engine::new();
        // Another path of the engine for each: what a process does once with an engine happens again.
        let process = |number: u32| {
            let program = engine.home.path().join(format!("docker{number}"));
            install(&engine.program, &program);
            engine.sandbox_of(program, |o| o.idle_timeout = Duration::from_secs(1))
        };
        let first = process(1);
        let job = "sleep 8 >/dev/null 2>&1 &";
        owned("s", first.tool_bash(job, None, None)).await.unwrap();
        let left = engine.containers();
        drop(first);
        tokio::time::sleep(Duration::from_millis(2500)).await;
        owned("t", process(2).tool_bash("true", None, None))
            .await
            .unwrap();
        assert!(
            engine.containers().contains(&left[0]),
            "removed with its job"
        );
        tokio::time::sleep(Duration::from_secs(7)).await;
        owned("u", process(3).tool_bash("true", None, None))
            .await
            .unwrap();
        assert!(!engine.containers().contains(&left[0]), "idle, and kept");
    }

    #[tokio::test]
    async fn a_resting_session_keeps_its_files() {
        let engine = Engine::new();
        let sandbox = engine.sandbox(|_| {});
        owned("s", sandbox.tool_write("a", "kept")).await.unwrap();
        sandbox.rest_session("s").await;
        assert_eq!(engine.count("stop"), 1);
        let read = owned("s", sandbox.tool_bash("cat a", None, None));
        assert_eq!(read.await.unwrap(), "kept");
        sandbox.close().await;
    }

    #[tokio::test]
    async fn an_engine_that_stops_is_an_error_until_it_is_back() {
        let engine = Engine::new();
        let sandbox = engine.sandbox(|_| {});
        sandbox.tool_write("a", "kept").await.unwrap();
        engine.set("down", "");
        let (command, file) = telltale(engine.home.path());
        let error = sandbox.tool_bash(&command, None, None).await.unwrap_err();
        assert_eq!(error.code(), Some(SANDBOX_UNAVAILABLE), "{error}");
        assert!(!file.exists());
        engine.unset("down");
        assert_eq!(
            sandbox.tool_bash("cat a", None, None).await.unwrap(),
            "kept"
        );
        sandbox.close().await;
    }

    #[tokio::test]
    async fn only_what_ish_left_is_removed_at_the_next_start() {
        let engine = Engine::new();
        let first = engine.sandbox(|_| {});
        first.tool_write("a", "1").await.unwrap();
        let mine = engine.containers();
        let installation =
            std::fs::read_to_string(engine.home.path().join("records/installation")).unwrap();
        let prefix = format!("ish-{}-r-", &installation.trim()[..8]);
        let make = |name: &str, label: &str| {
            let script = "while :; do sleep 1; done";
            let made = std::process::Command::new(&engine.program)
                .args(["run", "--detach", "--name", name, "--label", label])
                .args(["--workdir", "/w", "--entrypoint", "sh", "img", "-c", script])
                .output()
                .unwrap();
            assert!(made.status.success());
        };
        let label = format!("io.github.ish-harness.installation={}", installation.trim());
        make(&format!("{prefix}dead"), &label);
        make(&format!("{prefix}unlabelled"), "x=y");
        make("theirs", &label);
        // A second process: the same engine under another path, as the first use is once per process and engine.
        let other = engine.home.path().join("docker2");
        install(&engine.program, &other);
        let places = ContainerPlaces::new(ContainerOptions::new("img:1"), &[])
            .unwrap()
            .with_engine(
                EngineKind::Docker,
                other,
                engine.home.path().join("records"),
            );
        let settings = SeparateSettings {
            working_dir: "/workspace".into(),
            default_timeout: None,
            folders: Vec::new(),
        };
        let second = SeparateSandbox::new(Arc::new(places), settings).unwrap();
        second.tool_write("a", "2").await.unwrap();
        let left = engine.containers();
        assert!(!left.contains(&format!("{prefix}dead")), "{left:?}");
        assert!(left.contains(&format!("{prefix}unlabelled")));
        assert!(left.contains(&"theirs".to_string()));
        assert!(left.contains(&mine[0]), "one in use stays");
        first.close().await;
        second.close().await;
    }

    /// Other options make another container: the session is told once that the one it had is gone. That one is left
    /// alone, because nothing tells it from the container of another sandbox of the session; it goes with the session.
    #[tokio::test]
    async fn a_session_whose_options_changed_is_told_that_its_container_is_gone() {
        let engine = Engine::new();
        let in_session = |sandbox: SeparateSandbox| {
            with_job_owner(Some("s1".into()), async move {
                sandbox
                    .tool_bash("echo x >>kept; wc -l <kept", None, None)
                    .await
            })
        };
        let first = engine.sandbox(|_| {});
        assert_eq!(in_session(first.clone()).await.unwrap().trim(), "1");
        // While it is in use, another sandbox of the same session has a container beside it.
        let beside = engine.sandbox(|options| options.max_processes = 9);
        assert_eq!(in_session(beside.clone()).await.unwrap().trim(), "1");
        assert_eq!(engine.containers().len(), 2);
        drop((first, beside));
        let changed = engine.sandbox(|options| options.network = true);
        let error = in_session(changed.clone()).await.unwrap_err();
        assert_eq!(error.code(), Some(SANDBOX_GONE), "{error}");
        assert_eq!(in_session(changed.clone()).await.unwrap().trim(), "1");
        assert_eq!(in_session(changed.clone()).await.unwrap().trim(), "2");
        assert_eq!(engine.containers().len(), 3);
        assert!(changed.close_session("s1").await.is_empty());
        assert_eq!(engine.containers().len(), 0);
        // Loaded again, it hears that its container is gone.
        let again = engine.sandbox(|options| options.network = true);
        let error = in_session(again.clone()).await.unwrap_err();
        assert_eq!(error.code(), Some(SANDBOX_GONE), "{error}");
        assert_eq!(in_session(again).await.unwrap().trim(), "1");
    }

    /// An agent and its subagent may each have a sandbox: a later process finds both containers, whichever is used first,
    /// and one that another sandbox still uses outlives the close of the first.
    #[tokio::test]
    async fn two_sandboxes_of_a_session_keep_their_files_in_a_later_process() {
        let engine = Engine::new();
        let both = || {
            ["img:a", "img:b"].map(|image| engine.sandbox(|options| options.image = image.into()))
        };
        for (sandbox, text) in both().iter().zip(["a", "b"]) {
            owned("s", sandbox.tool_write("kept", text)).await.unwrap();
        }
        for (process, order) in [[0, 1], [1, 0]].into_iter().enumerate() {
            // Another path of the engine: what a process does once with an engine happens again.
            let program = engine.home.path().join(format!("docker{process}"));
            install(&engine.program, &program);
            let sandboxes = ["img:a", "img:b"]
                .map(|image| engine.sandbox_of(program.clone(), |o| o.image = image.into()));
            for at in order {
                let read = owned("s", sandboxes[at].tool_bash("cat kept", None, None)).await;
                assert_eq!(read.unwrap(), ["a", "b"][at], "{order:?}");
            }
            assert_eq!(engine.containers().len(), 2);
        }
        let [first, second] = both();
        for sandbox in [&first, &second] {
            owned("s", sandbox.tool_bash("cat kept", None, None))
                .await
                .unwrap();
        }
        assert!(first.close_session("s").await.is_empty());
        assert_eq!(engine.containers().len(), 1);
        let read = owned("s", second.tool_bash("cat kept", None, None));
        assert_eq!(read.await.unwrap(), "b");
        assert!(second.close_session("s").await.is_empty());
        assert_eq!(engine.containers().len(), 0);
    }

    /// A subagent's sandbox that is used for the first time in a later process, or after a close, took no files from
    /// anybody. One that has other options by then did.
    #[tokio::test]
    async fn the_first_use_of_a_known_sandbox_is_no_loss() {
        let engine = Engine::new();
        let opened = |images: [&str; 3]| {
            let sandboxes = images.map(|image| engine.sandbox(|o| o.image = image.into()));
            SeparateSandbox::session_opened(&sandboxes, "s", &[]);
            sandboxes
        };
        let write = |sandbox: &SeparateSandbox| {
            let sandbox = sandbox.clone();
            async move { owned("s", sandbox.tool_write("kept", "x")).await }
        };
        write(&opened(["img:a", "img:b", "img:c"])[0])
            .await
            .unwrap();
        assert_eq!(engine.containers().len(), 1, "opening starts nothing");
        write(&opened(["img:a", "img:b", "img:c"])[1])
            .await
            .unwrap();
        assert!(opened(["img:a", "img:b", "img:c"])[0]
            .close_session("s")
            .await
            .is_empty());
        let later = opened(["img:a", "img:b", "img:new"]);
        write(&opened(["img:a", "img:b", "img:c"])[2])
            .await
            .unwrap();
        let error = write(&later[2]).await.unwrap_err();
        assert_eq!(error.code(), Some(SANDBOX_GONE), "{error}");
        write(&later[2]).await.unwrap();
    }

    #[tokio::test]
    async fn a_large_output_is_stored_where_read_reaches_it() {
        let engine = Engine::new();
        let sandbox = engine.sandbox(|_| {});
        let text = sandbox
            .tool_bash(
                "i=0; while [ $i -lt 20000 ]; do echo line $i; i=$((i+1)); done",
                None,
                None,
            )
            .await
            .unwrap();
        assert!(text.len() < 60_000);
        let path = text
            .split_whitespace()
            .find(|word| word.starts_with("/tmp/.ish/"))
            .expect("the place of the whole output");
        let parts = sandbox.tool_read(path, 10_000, 1, 0).await.unwrap();
        assert!(format!("{parts:?}").contains("line 9999"), "{parts:?}");
        sandbox.close().await;
    }

    /// `write` and `edit` put no mark of a hidden value where the file has the value, however large it is; a file that
    /// holds that text itself stays writable.
    #[tokio::test]
    async fn what_was_hidden_from_the_model_is_not_overwritten() {
        let engine = Engine::new();
        let sandbox = engine.sandbox(|_| {});
        let content = |path: &str| {
            let (sandbox, path) = (sandbox.clone(), format!("/workspace/{path}"));
            async move {
                let got = sandbox.download_files(vec![path]).await.unwrap();
                got.into_iter()
                    .next()
                    .unwrap()
                    .map(|bytes| String::from_utf8(bytes).unwrap())
            }
        };
        let filler = "x".repeat(1_200_000);
        for filler in ["", filler.as_str()] {
            let real = format!("key = abc\n{filler}");
            sandbox.tool_write("conf", &real).await.unwrap();
            let hidden = format!("key = [redacted]\n{filler}");
            let refused = sandbox.tool_write("conf", &hidden).await.unwrap_err();
            assert!(
                refused.to_string().contains("'conf' was not written"),
                "{refused}"
            );
            assert_eq!(content("conf").await.unwrap(), real);

            let own = format!("shows [redacted]\n{filler}");
            let upload = Upload {
                path: "/workspace/own".into(),
                content: own.clone().into(),
            };
            assert_eq!(sandbox.upload_files(vec![upload]).await.unwrap(), [Ok(())]);
            let changed = format!("{own}more\n");
            sandbox.tool_write("own", &changed).await.unwrap();
            assert_eq!(content("own").await.unwrap(), changed);
        }
        assert!(sandbox.tool_write("new", "[redacted]").await.is_err());
        assert_eq!(content("new").await, Err(FileError::NotFound));
        let edit = [EditSpec {
            old_string: "abc".into(),
            new_string: "[redacted]".into(),
        }];
        assert!(sandbox.tool_edit("conf", &edit).await.is_err());
        assert!(content("conf").await.unwrap().starts_with("key = abc\n"));
        sandbox.close().await;
    }

    #[tokio::test]
    async fn the_note_for_the_model_says_what_the_place_is() {
        let engine = Engine::new();
        let shared = engine.home.path().join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        let work = engine.home.path().join("work dir");
        std::fs::create_dir_all(&work).unwrap();
        let sandbox = engine.sandbox(|options| {
            options.working_dir = work.to_string_lossy().into_owned();
            options.mounts = vec![Mount {
                source: shared.clone(),
                target: "/data".into(),
                writable: false,
            }];
        });
        let note = sandbox.prompt_note();
        for part in [
            "run in a sandbox",
            "work dir`",
            "no network",
            "`/data`",
            "read-only",
        ] {
            assert!(note.contains(part), "{part}: {note}");
        }
        sandbox.close().await;
    }

    async fn call(tool: &Arc<dyn ToolBackend>, arguments: serde_json::Value) -> String {
        match tool.call(arguments).await {
            Ok(text) => text,
            Err(text) => format!("ERROR {text}"),
        }
    }

    /// Every tool gives the same answers in a container as in a folder of this machine, whichever shell its `sh` is.
    #[tokio::test]
    async fn tools_answer_as_in_a_local_folder() {
        for shell in ["sh", "dash", "busybox sh"] {
            let program = shell.split(' ').next().unwrap();
            let there = std::process::Command::new(program)
                .args(["-c", ":"])
                .output();
            if shell != "sh" && there.is_err() {
                eprintln!("not run here with {shell}: it is not installed");
                continue;
            }
            tools_answer_alike(shell).await;
        }
    }

    async fn tools_answer_alike(shell: &str) {
        let engine = Engine::new();
        engine.set("shell", shell);
        let folder = tempfile::tempdir().unwrap();
        let local = LocalSandbox::new(folder.path().to_str().unwrap());
        let sandbox = engine.sandbox(|_| {});
        let selection = ToolSelection {
            grep: true,
            glob: true,
            ls: true,
            ..Default::default()
        };
        let here = Sandbox::from(local).coding_tools(&selection).tools;
        let there = Sandbox::from(sandbox.clone())
            .coding_tools(&selection)
            .tools;
        let names = |tools: &[Arc<dyn ToolBackend>]| -> Vec<(String, Option<serde_json::Value>)> {
            tools
                .iter()
                .map(|t| (t.name().to_string(), t.schema_json()))
                .collect()
        };
        assert_eq!(names(&here), names(&there));
        let steps = [
            (
                "bash",
                json!({"command": "mkdir -p src/deep .git/x node_modules/m; printf 'fn a() {}\\nfn B() {}\\n' > src/a.rs; printf 'x\\0y fn\\n' > src/bin; printf 'fn deep\\n' > src/deep/b.rs; echo 'fn git' > .git/x/c; echo 'fn dep' > node_modules/m/i.js; echo hidden fn > .hidden; ln -s a.rs src/link; mkdir ln; ln -s ../src/deep ln/dl; ln -s dl ln/dl2; ln -s /etc ln/out; : > 'src/with space'"}),
            ),
            ("ls", json!({})),
            ("ls", json!({"path": "src"})),
            ("ls", json!({"path": "nowhere"})),
            ("glob", json!({"pattern": "*.rs"})),
            ("glob", json!({"pattern": "**/*.rs"})),
            ("glob", json!({"pattern": "src/*"})),
            ("glob", json!({"pattern": "**/*.rs", "path": "src"})),
            ("glob", json!({"pattern": "*.none"})),
            ("grep", json!({"pattern": "fn"})),
            ("grep", json!({"pattern": "fn b", "path": "src"})),
            ("grep", json!({"pattern": "fn", "path": "src/a.rs"})),
            // A link the call names: to a file, to a folder, to a link, and out of the folder.
            ("grep", json!({"pattern": "fn", "path": "src/link"})),
            ("grep", json!({"pattern": "fn", "path": "ln/dl"})),
            ("grep", json!({"pattern": "fn", "path": "ln/dl2"})),
            ("grep", json!({"pattern": "fn", "path": "ln/out"})),
            ("grep", json!({"pattern": "fn", "path": "node_modules"})),
            ("grep", json!({"pattern": "("})),
            ("grep", json!({"pattern": "fn", "path": "nowhere"})),
            (
                "write",
                json!({"path": "n/new.txt", "content": "1\n2\n3\n"}),
            ),
            ("write", json!({"path": "src", "content": "x"})),
            ("read", json!({"path": "n/new.txt"})),
            (
                "read",
                json!({"path": "n/new.txt", "offset": 2, "limit": 1}),
            ),
            ("read", json!({"path": "n/none"})),
            ("read", json!({"path": "src"})),
            ("read", json!({"path": "src/bin"})),
            (
                "edit",
                json!({"path": "n/new.txt", "edits": [{"old_string": "2", "new_string": "two"}]}),
            ),
            (
                "edit",
                json!({"path": "n/new.txt", "edits": [{"old_string": "absent", "new_string": "y"}]}),
            ),
            (
                "edit",
                json!({"path": "n/none", "edits": [{"old_string": "a", "new_string": "y"}]}),
            ),
            ("read", json!({"path": "n/new.txt"})),
            (
                "bash",
                json!({"command": "cat n/new.txt; echo err >&2; exit 7"}),
            ),
            ("bash", json!({"command": "true"})),
            ("bash", json!({"command": " "})),
            ("bash", json!({"command": "pwd", "cwd": "nowhere"})),
        ];
        let mut different = Vec::new();
        for (name, arguments) in steps {
            let find = |tools: &[Arc<dyn ToolBackend>]| {
                tools.iter().find(|t| t.name() == name).unwrap().clone()
            };
            let a = call(&find(&here), arguments.clone()).await;
            let b = call(&find(&there), arguments.clone()).await;
            let real = folder.path().canonicalize().unwrap().display().to_string();
            let a = a
                .replace(&real, "/workspace")
                .replace(folder.path().to_str().unwrap(), "/workspace");
            if a != b {
                different.push(format!(
                    "{name} {arguments}\n  local:     {a:?}\n  container: {b:?}"
                ));
            }
        }
        assert!(different.is_empty(), "{shell}: {}", different.join("\n"));
        sandbox.close().await;
    }

    #[tokio::test]
    async fn an_engine_that_is_down_ends_the_run() {
        let engine = Engine::new();
        engine.set("down", "");
        let sandbox = engine.sandbox(|_| {});
        for tool in Sandbox::from(sandbox).agent_tools() {
            let arguments = match tool.name() {
                "bash" => json!({"command": "true"}),
                "edit" => json!({"path": "a", "edits": [{"old_string": "a", "new_string": "b"}]}),
                "write" => json!({"path": "a", "content": "b"}),
                "grep" | "glob" => json!({"pattern": "a"}),
                _ => json!({"path": "a"}),
            };
            let context = ToolCallContext {
                source_data: None,
                cancellation: None,
                trace_id: None,
                parent_span_id: None,
            };
            let answer = tool.call_parts(arguments, context).await;
            assert!(
                matches!(answer, Err(ToolCallError::Fatal(_))),
                "{}",
                tool.name()
            );
        }
    }
}
