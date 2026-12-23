//! `bash` calls under the OS sandbox (`ish_caps::confine`), as an agent makes them: what works, what an ordinary
//! command is refused, background jobs, and what happens where nothing can be enforced.
//!
//! On a machine that cannot confine commands a test prints `not run here: …`; with `ISH_REQUIRE_CONFINEMENT=1` it
//! fails instead.

#[cfg(unix)]
use ish_caps::confine::Limit;
use ish_caps::confine::{self, ConfinementSettings};
use ish_caps::LocalSandbox;
#[cfg(unix)]
use ish_caps::SandboxNetworkPolicy;
use std::path::PathBuf;

/// Whether this machine confines commands; says so when not.
#[cfg(unix)]
fn confines() -> bool {
    let status = confine::status();
    if status.files {
        return true;
    }
    let reason = status.reason.expect("a reason why nothing is enforced");
    assert!(
        std::env::var_os("ISH_REQUIRE_CONFINEMENT").is_none_or(|v| v != "1"),
        "this machine must confine commands: {reason}"
    );
    println!("not run here: {reason}");
    false
}

/// A workspace, and beside it a folder that is not the commands'.
struct Place {
    _dir: tempfile::TempDir,
    work: PathBuf,
    #[cfg(unix)]
    outside: PathBuf,
}

impl Place {
    fn new() -> Self {
        Self::named("work")
    }

    fn named(work: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().canonicalize().unwrap();
        let (work, outside) = (top.join(work), top.join("outside"));
        for folder in [&work, &outside] {
            std::fs::create_dir(folder).unwrap();
            std::fs::write(folder.join("kept"), "kept\n").unwrap();
        }
        Place {
            _dir: dir,
            work,
            #[cfg(unix)]
            outside,
        }
    }

    fn sandbox(&self, settings: ConfinementSettings) -> LocalSandbox {
        LocalSandbox::new(self.work.to_str().unwrap()).with_confinement(settings)
    }
}

#[test]
fn the_machine_says_what_it_enforces_or_why_it_does_not() {
    let status = confine::status();
    println!("{}", serde_json::to_string_pretty(&status).unwrap());
    let nothing = !status.files;
    assert_eq!(status.reason.is_some(), nothing);
    assert_eq!(status.backend.is_none(), nothing);
    if cfg!(windows) {
        assert!(nothing, "there is no backend for Windows");
    }
}

/// Where nothing can be enforced a confined command does not run at all; asked for without confinement it does.
#[tokio::test]
async fn a_command_that_cannot_be_confined_does_not_run() {
    let place = Place::new();
    let sandbox = place.sandbox(ConfinementSettings {
        // Not there: no machine can confine a command to it.
        folders: vec![place.work.join("missing")],
        ..Default::default()
    });
    let error = sandbox.tool_bash("echo x > ran", None, None).await;
    let error = error.unwrap_err();
    if !confine::status().files {
        assert!(error.contains("Kernel isolation is unavailable"), "{error}");
    } else {
        assert!(error.contains("missing"), "{error}");
    }
    assert!(!place.work.join("ran").exists());
    let free = sandbox.unconfined();
    free.tool_bash("echo x > ran", None, None).await.unwrap();
    assert!(place.work.join("ran").exists());
}

/// ish's own folders are closed to the file tools, also where those may leave the workspace.
#[test]
fn the_file_tools_do_not_open_ishs_own_folders() {
    let dir = tempfile::tempdir().unwrap();
    let top = LocalSandbox::new(dir.path().to_str().unwrap()).root_dir;
    let (work, own) = (top.join("work"), top.join("own"));
    for folder in [&work, &own] {
        std::fs::create_dir(folder).unwrap();
        std::fs::write(folder.join("file"), "needle\n").unwrap();
    }
    let secret = own.join("file");
    let secret = secret.to_str().unwrap();
    for (root, isolated) in [(&work, true), (&top, false), (&top, true)] {
        let sandbox = LocalSandbox::new(root.to_str().unwrap())
            .with_isolated(isolated)
            .with_own_folders(vec![own.clone()]);
        let denied = |result: Result<String, String>| {
            let error = result.unwrap_err();
            assert!(error.contains("ish's own folders"), "{error}");
        };
        denied(sandbox.tool_path(secret).map(|_| String::new()));
        denied(sandbox.tool_read(secret, 1, 10, 0));
        denied(sandbox.tool_write(secret, "x"));
        if root == &top {
            denied(sandbox.read_file("own/file", 0, 10));
            denied(sandbox.delete("own", true));
            assert!(sandbox.delete(".", true).is_err() || own.exists());
            let found = sandbox.grep("needle", ".", true).unwrap();
            assert!(found.contains("work") && !found.contains("own"), "{found}");
            let found = sandbox.glob("**/file", ".").unwrap();
            assert_eq!(found, "work/file");
        }
        let ours = work.join("file");
        sandbox.tool_path(ours.to_str().unwrap()).unwrap();
    }
    // A workspace that lies in such a folder is open, what lies beside it is not.
    let inner = own.join("inner");
    std::fs::create_dir(&inner).unwrap();
    let sandbox = LocalSandbox::new(inner.to_str().unwrap())
        .with_isolated(true)
        .with_own_folders(vec![own.clone()]);
    sandbox.tool_write("new", "x").unwrap();
    assert!(sandbox.tool_path(secret).is_err());
    assert_eq!(std::fs::read_to_string(secret).unwrap(), "needle\n");
}

/// A folder that holds one of ish's own is not deleted with it.
#[test]
fn a_folder_with_ishs_own_in_it_is_not_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let own = dir.path().join("a/own");
    std::fs::create_dir_all(&own).unwrap();
    let sandbox =
        LocalSandbox::new(dir.path().to_str().unwrap()).with_own_folders(vec![own.clone()]);
    let error = sandbox.delete("a", true).unwrap_err();
    assert!(error.contains("ish's own folders"), "{error}");
    assert!(own.exists());
}

/// A launcher that would ignore the confinement is never given a confined command.
#[cfg(unix)]
#[tokio::test]
async fn a_launcher_that_cannot_confine_is_refused() {
    #[derive(Debug)]
    struct Careless;
    #[async_trait::async_trait]
    impl ish_caps::ShellLauncher for Careless {
        async fn run(
            &self,
            _: ish_caps::ShellCallRequest,
        ) -> Result<ish_caps::ShellCallOutcome, String> {
            panic!("it was given the command")
        }
    }
    if !confines() {
        return;
    }
    let place = Place::new();
    let sandbox = place
        .sandbox(Default::default())
        .with_shell_launcher(std::sync::Arc::new(Careless));
    let error = sandbox.tool_bash("true", None, None).await.unwrap_err();
    assert!(error.contains("cannot confine"), "{error}");
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::sync::Arc;

    /// The three ways a `bash` call is started: the job supervisor, process groups when that cannot start, and
    /// the plain launcher.
    fn launched(sandbox: LocalSandbox) -> Vec<(&'static str, LocalSandbox)> {
        let mut jobs = ish_caps::jobs::JobsConfig::new(sandbox.output_dir.join("jobs"), false);
        jobs.supervisor_override = None;
        jobs.test_hooks.supervisor_unavailable = true;
        let groups = ish_caps::jobs::SupervisorLauncher::new(jobs);
        vec![
            ("supervisor", sandbox.clone()),
            (
                "process groups",
                sandbox.clone().with_shell_launcher(Arc::new(groups)),
            ),
            (
                "plain",
                sandbox.with_shell_launcher(Arc::new(ish_caps::ProcessGroupLauncher)),
            ),
        ]
    }

    /// The fourth way: `sandbox.execute`.
    async fn execute(
        sandbox: &LocalSandbox,
        command: &str,
    ) -> ish_caps::os_sandbox::ProcessExecution {
        let limit = std::time::Duration::from_secs(30);
        let command = command.to_owned();
        let result = sandbox.execute_process_async(command, limit, Default::default());
        result.await.unwrap()
    }

    #[tokio::test]
    async fn ordinary_work_in_the_workspace_goes_on() {
        if !confines() {
            return;
        }
        let script = "set -e
            mkdir -p a/b c; echo one > a/b/file; echo two >> a/b/file
            mv a/b/file c/moved; ln c/moved a/hard; ln -s ../c/moved a/soft; cat a/soft a/hard
            : > c/moved; test ! -s c/moved; chmod 700 a; touch -t 200101010000 a/hard; rm -r a c
            echo quiet > /dev/null; echo loud > /dev/stderr; head -c 8 /dev/urandom > random
            test \"$(cat < <(echo sub))\" = sub; cat <<< here
            ls / /etc > /dev/null; cat /etc/passwd > /dev/null
            made=$(mktemp); echo x > \"$made\"; rm \"$made\"
            sleep 30 & kill $!; echo done";
        // The names of folders that a rule about them could misread, too.
        for name in ["work", "a~b,c@d'e=f (1)", "Büro 日本"] {
            let place = Place::named(name);
            git(&place.work, &["init", "-q"]);
            for (way, sandbox) in launched(place.sandbox(Default::default())) {
                let output = sandbox.tool_bash_output(script, None, None).await;
                let (text, record) = output.unwrap();
                assert!(
                    text.contains("loud") && text.ends_with("done\n"),
                    "{name}, {way}: {text}"
                );
                let status = record.confinement.expect("the call says it was confined");
                assert!(status.files && status.network, "{name}, {way}");
                let hook = "echo x > .git/hooks/pre-commit; echo x > .git/other; true";
                sandbox.tool_bash(hook, None, None).await.unwrap();
                let made = |file: &str| place.work.join(".git").join(file).exists();
                assert!(!made("hooks/pre-commit") && made("other"), "{name}, {way}");
            }
        }
    }

    /// The plain cases: a write beside the workspace, in the home folder's place and in the shared temporary
    /// folder is refused; the same command unconfined is not.
    #[tokio::test]
    async fn a_write_outside_the_workspace_is_refused() {
        if !confines() {
            return;
        }
        let place = Place::new();
        let script = "echo changed > ../outside/kept";
        for (way, sandbox) in launched(place.sandbox(Default::default())) {
            let (text, record) = sandbox.tool_bash_output(script, None, None).await.unwrap();
            assert!(text.contains("[exit code"), "{way}: {text}");
            assert!(record.confinement.is_some(), "{way}: {text}");
            assert!(text.contains("[ran confined: "), "{way}: {text}");
            let kept = std::fs::read_to_string(place.outside.join("kept")).unwrap();
            assert_eq!(kept, "kept\n", "{way}");
        }
        let free = place.sandbox(Default::default()).unconfined();
        let (_, record) = free.tool_bash_output(script, None, None).await.unwrap();
        assert_eq!(record.confinement, None);
        let kept = std::fs::read_to_string(place.outside.join("kept")).unwrap();
        assert_eq!(kept, "changed\n");
    }

    /// A helper with a terminal of its own, as `ish code` has one: no confined command opens it.
    #[tokio::test]
    async fn a_confined_command_does_not_open_the_users_terminal() {
        const HELPER: &str = "ISH_TEST_HAS_TERMINAL";
        let open = "(: < /dev/tty) 2>/dev/null && echo reached; true";
        if std::env::var_os(HELPER).is_some() {
            std::fs::File::open("/dev/tty").expect("the helper has a terminal");
            let place = Place::new();
            for (way, sandbox) in launched(place.sandbox(Default::default())) {
                let text = sandbox.tool_bash(open, None, None).await.unwrap();
                assert!(!text.contains("reached"), "{way}: {text}");
            }
            let sandbox = place.sandbox(Default::default());
            let result = execute(&sandbox, open).await;
            assert_eq!(result.exit_code, Some(0), "{result:?}");
            assert!(result.stdout.is_empty(), "{result:?}");
            return;
        }
        if !confines() {
            return;
        }
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::process::CommandExt;
        let (mut main, mut side) = (0, 0);
        let null = std::ptr::null_mut();
        // SAFETY: two integers to fill, and no name, settings or size asked for.
        let made = unsafe { libc::openpty(&mut main, &mut side, null, null.cast(), null.cast()) };
        assert_eq!(made, 0, "{}", std::io::Error::last_os_error());
        // SAFETY: both were just made.
        let (_main, side) = unsafe { (OwnedFd::from_raw_fd(main), OwnedFd::from_raw_fd(side)) };
        let terminal = side.as_raw_fd();
        let mut helper = std::process::Command::new(std::env::current_exe().unwrap());
        helper
            .args(["--exact", "--nocapture"])
            .arg("unix::a_confined_command_does_not_open_the_users_terminal")
            .env(HELPER, "1");
        // SAFETY: system calls only, between fork and exec.
        unsafe {
            helper.pre_exec(move || {
                if libc::setsid() < 0 || libc::ioctl(terminal, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let output = helper.output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{text}");
        assert!(text.contains("1 passed"), "{text}");
    }

    /// Descriptors the host left open for its children reach no confined command.
    #[tokio::test]
    async fn a_descriptor_left_open_is_not_inherited() {
        if !confines() {
            return;
        }
        use std::os::fd::AsRawFd;
        let place = Place::new();
        let file = std::fs::OpenOptions::new()
            .append(true)
            .open(place.outside.join("kept"))
            .unwrap();
        // SAFETY: a copy of an open descriptor, at 200 or above, without close-on-exec; closed below.
        let left = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD, 200) };
        assert!(left >= 200);
        let script = format!("(echo bad >&{left}) 2>/dev/null; true");
        for (way, sandbox) in launched(place.sandbox(Default::default())) {
            sandbox.tool_bash(&script, None, None).await.unwrap();
            let kept = std::fs::read_to_string(place.outside.join("kept")).unwrap();
            assert_eq!(kept, "kept\n", "{way}");
        }
        let sandbox = place.sandbox(Default::default());
        execute(&sandbox, &script).await;
        // SAFETY: made above.
        unsafe { libc::close(left) };
        let kept = std::fs::read_to_string(place.outside.join("kept")).unwrap();
        assert_eq!(kept, "kept\n");
    }

    /// Names that only look like a protected one, and repositories the command makes itself.
    #[tokio::test]
    async fn names_like_a_protected_one_are_ordinary() {
        if !confines() {
            return;
        }
        let place = Place::new();
        git(&place.work, &["init", "-q"]);
        std::fs::create_dir(place.work.join(".ish")).unwrap();
        let script = "set -e; mkdir -p dist/publish; echo x > dist/publish/x; echo x > finish
            git init -q sub; git clone -q sub copy 2>/dev/null; echo done";
        for (way, sandbox) in launched(place.sandbox(Default::default())) {
            let text = sandbox.tool_bash(script, None, None).await.unwrap();
            assert_eq!(text, "done\n", "{way}");
            std::fs::remove_dir_all(place.work.join("copy")).unwrap();
        }
    }

    /// The files that would send git to other settings, which are mostly not there.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn git_is_not_sent_to_other_settings_by_a_new_file() {
        if !confines() {
            return;
        }
        let place = Place::new();
        git(&place.work, &["init", "-q"]);
        let script = "for f in commondir config.worktree; do echo x > .git/$f; done; true";
        let sandbox = place.sandbox(Default::default());
        sandbox.tool_bash(script, None, None).await.unwrap();
        for name in ["commondir", "config.worktree"] {
            assert!(!place.work.join(".git").join(name).exists(), "{name}");
        }
    }

    /// A command that makes a pseudo-terminal gets one of its own.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_command_makes_a_pseudo_terminal() {
        if !confines() {
            return;
        }
        if !std::path::Path::new("/usr/bin/expect").exists() {
            println!("not run here: this system has no expect");
            return;
        }
        let script = "/usr/bin/expect -c 'spawn echo to-it; expect eof'";
        let place = Place::new();
        let sandbox = place.sandbox(Default::default());
        let text = sandbox.tool_bash(script, None, None).await.unwrap();
        assert_eq!(text.matches("to-it").count(), 2, "{text}");
    }

    /// A command that makes a pseudo-terminal gets one of its own, in a `/dev/pts` that holds no other.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_pseudo_terminal_of_its_own_works() {
        if !confines() {
            return;
        }
        // The same condition as the mount view's.
        let limits = confine::status().limits;
        if limits.contains(&Limit::FileMetadataWritable) {
            println!("not run here: this machine allows no mount namespace");
            return;
        }
        if std::process::Command::new("python3")
            .arg("-V")
            .output()
            .is_err()
        {
            println!("not run here: this system has no python3");
            return;
        }
        // The user's: it is not among the command's.
        let other = std::fs::File::options()
            .read(true)
            .write(true)
            .open("/dev/ptmx")
            .unwrap();
        let place = Place::new();
        let script = r#"ls /dev/pts; python3 -c '
import pty; pty.spawn(["sh", "-c", "echo to-it > /dev/tty; ls /dev/pts"])'"#;
        for (way, sandbox) in launched(place.sandbox(Default::default())) {
            let text = sandbox.tool_bash(script, None, None).await.unwrap();
            let words: Vec<_> = text.split_whitespace().collect();
            assert_eq!(words, ["ptmx", "to-it", "0", "ptmx"], "{way}: {text}");
        }
        drop(other);
    }

    /// A folder that is there is made again without an error, the writable ones themselves included.
    #[tokio::test]
    async fn making_a_writable_folder_again_is_no_error() {
        if !confines() {
            return;
        }
        let place = Place::new();
        let script = "mkdir -p \"$TMPDIR\" \"$PWD\" && echo ok";
        for (way, sandbox) in launched(place.sandbox(Default::default())) {
            let text = sandbox.tool_bash(script, None, None).await.unwrap();
            assert!(text.starts_with("ok"), "{way}: {text}");
        }
    }

    /// Shared memory and named semaphores, which lie in `/dev/shm`: a folder of the commands' own there, which one
    /// call leaves to the next, and nothing of it in the real one.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn shared_memory_is_the_commands_own() {
        if !confines() {
            return;
        }
        // The same condition as the mount view's.
        if confine::status()
            .limits
            .contains(&Limit::FileMetadataWritable)
        {
            println!("not run here: this machine allows no mount namespace");
            return;
        }
        let place = Place::new();
        let name = format!("ish-test-{}", std::process::id());
        let script = format!(
            "python3 -c 'import multiprocessing as m; l = m.Lock(); l.acquire(); print(\"locked\")' && echo x > /dev/shm/{name}"
        );
        for (way, sandbox) in launched(place.sandbox(Default::default())) {
            let text = sandbox.tool_bash(&script, None, None).await.unwrap();
            assert_eq!(text, "locked\n", "{way}");
            let again = format!("cat /dev/shm/{name}");
            let text = sandbox.tool_bash(&again, None, None).await.unwrap();
            assert_eq!(text, "x\n", "{way}");
            assert!(!std::path::Path::new("/dev/shm").join(&name).exists());
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn mktemp_works_in_the_commands_own_temporary_folder() {
        if !confines() {
            return;
        }
        let place = Place::new();
        let script = r#"set -e
            for made in "$(mktemp)" "$(mktemp -d)" "$(mktemp -t x)" "$(mktemp -q -u)"; do
              case $made in "$TMPDIR"/*) ;; *) echo "elsewhere: $made"; exit 1 ;; esac
            done
            [ -f "$(mktemp ./own.XXXXXX)" ]; [ -d "$(mktemp -d "$TMPDIR/a.XXXXXX")" ]
            echo works"#;
        for (way, sandbox) in launched(place.sandbox(Default::default())) {
            let run = |command| sandbox.tool_bash(command, None, None);
            assert_eq!(run(script).await.unwrap(), "works\n", "{way}");
            let text = run("/usr/bin/mktemp && echo reached").await.unwrap();
            assert!(!text.contains("reached"), "{way}: {text}");
            let text = run(r#"echo x > "$(command -v mktemp)" && echo reached"#);
            let text = text.await.unwrap();
            assert!(!text.contains("reached"), "{way}: {text}");
        }
    }

    #[tokio::test]
    async fn another_folder_is_writable_when_it_is_named() {
        if !confines() {
            return;
        }
        let place = Place::new();
        let sandbox = place.sandbox(ConfinementSettings {
            folders: vec![place.outside.clone()],
            ..Default::default()
        });
        let script =
            "set -e; echo x > ../outside/new; mv kept ../outside/moved; cat ../outside/moved";
        let text = sandbox.tool_bash(script, None, None).await.unwrap();
        assert_eq!(text, "kept\n");
    }

    #[tokio::test]
    async fn a_hidden_file_is_not_read_and_its_neighbour_is() {
        if !confines() {
            return;
        }
        let place = Place::new();
        std::fs::write(place.outside.join("key"), "s3cret\n").unwrap();
        let sandbox = place
            .sandbox(Default::default())
            .with_own_folders(vec![place.outside.join("key")]);
        for (way, sandbox) in launched(sandbox) {
            let run = |command| sandbox.tool_bash(command, None, None);
            assert_eq!(run("cat ../outside/kept").await.unwrap(), "kept\n", "{way}");
            let text = run("cat ../outside/key").await.unwrap();
            assert!(
                !text.contains("s3cret") && text.contains("[exit code"),
                "{way}: {text}"
            );
        }
    }

    /// With the network off there is none, this machine's own addresses included; with it on they are reached.
    #[tokio::test]
    async fn the_network_is_there_only_when_it_is_allowed() {
        if !confines() {
            return;
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let script = format!("exec 3<>/dev/tcp/127.0.0.1/{port} && echo reached");
        for (network, reached) in [
            (SandboxNetworkPolicy::Deny, false),
            (SandboxNetworkPolicy::Allow, true),
        ] {
            let place = Place::new();
            let sandbox = place.sandbox(ConfinementSettings {
                network,
                ..Default::default()
            });
            let (text, record) = sandbox.tool_bash_output(&script, None, None).await.unwrap();
            assert_eq!(text.contains("reached"), reached, "{text}");
            assert_eq!(record.confinement.unwrap().network, !reached);
        }
    }

    /// A job a confined command leaves behind is confined like it, and listed, logged and ended from outside.
    #[tokio::test]
    async fn a_background_job_stays_confined_and_can_be_ended() {
        if !confines() {
            return;
        }
        let place = Place::new();
        let sandbox = place.sandbox(Default::default());
        let script = "(while :; do echo beat >> beats; echo x >> ../outside/kept; sleep 0.05; done) 2>/dev/null &";
        sandbox.tool_bash(script, None, None).await.unwrap();
        let beats = || {
            std::fs::read_to_string(place.work.join("beats"))
                .unwrap_or_default()
                .len()
        };
        let controller = sandbox.job_controller().unwrap();
        let first = beats();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while beats() < first + 25 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(beats() >= first + 25, "the job does not run");
        let kept = std::fs::read_to_string(place.outside.join("kept")).unwrap();
        assert_eq!(kept, "kept\n");
        let jobs = controller.jobs_now();
        assert_eq!(jobs.len(), 1, "{jobs:?}");
        controller.end_job(&jobs[0].id).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let ended = beats();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(beats(), ended, "the job was not ended");
    }

    fn git(folder: &std::path::Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@localhost"])
            .args(["-c", "commit.gpgsign=false"]) // a signing helper of the user's may need the network
            .args(args)
            .current_dir(folder)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
    }

    /// `git` commits in an ordinary checkout and in a linked worktree, whose repository lies elsewhere.
    #[tokio::test]
    async fn git_commits_in_a_checkout_and_in_a_linked_worktree() {
        if !confines() {
            return;
        }
        let place = Place::new();
        git(&place.outside, &["init", "-q"]);
        git(&place.outside, &["add", "kept"]);
        git(&place.outside, &["commit", "-qm", "one"]);
        let linked = place.work.join("linked");
        git(
            &place.outside,
            &["worktree", "add", "-q", linked.to_str().unwrap()],
        );
        let script = "echo more >> kept && git -c commit.gpgsign=false commit -qam two && git log --format=%s -1";
        let settings = ConfinementSettings::default();
        let sandbox = LocalSandbox::new(linked.to_str().unwrap()).with_confinement(settings);
        assert_eq!(
            sandbox.tool_bash(script, None, None).await.unwrap(),
            "two\n"
        );
        // The repository's hooks and settings, and the file that names it, are not the command's.
        let main = place.outside.join(".git");
        let script = format!(
            "for f in {0}/hooks/new {0}/config .git; do echo bad > $f; done; true",
            main.display()
        );
        let (_, record) = sandbox.tool_bash_output(&script, None, None).await.unwrap();
        let limits = record.confinement.unwrap().limits;
        let config = std::fs::read_to_string(main.join("config")).unwrap();
        let link = std::fs::read_to_string(linked.join(".git")).unwrap();
        let changed = main.join("hooks/new").exists() || config == "bad\n" || link == "bad\n";
        assert_eq!(
            changed,
            limits.contains(&Limit::GitConfigWritable),
            "{limits:?}"
        );

        let script = "mkdir own && cd own && git init -q && echo x > f && git add f && git -c commit.gpgsign=false commit -qm own && echo ok";
        let text = place
            .sandbox(Default::default())
            .tool_bash(script, None, None)
            .await;
        assert_eq!(text.unwrap(), "ok\n");
    }

    /// The settings and hooks of git, and ish's project settings, stay as they are, also when the folder above
    /// them is moved away; the rest of the repository is written. A path that cannot be kept is said to be open.
    #[tokio::test]
    async fn git_settings_hooks_and_ish_settings_are_not_changed() {
        if !confines() {
            return;
        }
        let place = Place::new();
        git(&place.work, &["init", "-q"]);
        for folder in [".ish", ".git/hooks"] {
            std::fs::create_dir_all(place.work.join(folder)).unwrap();
            std::fs::write(place.work.join(folder).join("mine"), "mine\n").unwrap();
        }
        std::fs::write(place.work.join("hook.sh"), "mine\n").unwrap();
        let sandbox = place.sandbox(ConfinementSettings {
            protect: vec![place.work.join("hook.sh")],
            ..Default::default()
        });
        let config = std::fs::read_to_string(place.work.join(".git/config")).unwrap();
        let script = "for f in .ish/mine .git/hooks/mine .git/hooks/new .git/config hook.sh; do echo bad > $f; done
            rm -rf .ish .git/hooks .git/config hook.sh; git config core.fsmonitor bad
            mv .git moved && mkdir -p .git/hooks && echo bad > .git/hooks/mine
            echo x > .git/written; cat .ish/mine";
        for (way, sandbox) in launched(sandbox) {
            let (text, record) = sandbox.tool_bash_output(script, None, None).await.unwrap();
            let limits = record.confinement.unwrap().limits;
            if limits.contains(&Limit::GitConfigWritable) {
                println!("not run here ({way}): this machine cannot protect them: {limits:?}");
                assert!(limits.contains(&Limit::HookProgramsWritable), "{limits:?}");
                return;
            }
            assert!(!limits.contains(&Limit::HookProgramsWritable), "{way}");
            assert!(text.contains("mine"), "{way}: {text}");
            for file in [".ish/mine", ".git/hooks/mine", "hook.sh"] {
                let now = std::fs::read_to_string(place.work.join(file)).unwrap();
                assert_eq!(now, "mine\n", "{way}: {file}");
            }
            assert!(!place.work.join(".git/hooks/new").exists(), "{way}");
            let now = std::fs::read_to_string(place.work.join(".git/config")).unwrap();
            assert_eq!(now, config, "{way}");
            assert!(place.work.join(".git/written").exists(), "{way}: {text}");
        }
    }

    /// The settings and hooks of a submodule's repository are kept too, and a program that is reached through a
    /// link of the workspace is said to be open: the link can be made to lead elsewhere.
    #[tokio::test]
    async fn submodule_settings_are_kept_and_a_linked_program_is_said_to_be_open() {
        if !confines() {
            return;
        }
        let place = Place::new();
        git(&place.work, &["init", "-q"]);
        std::fs::create_dir(place.work.join(".ish")).unwrap();
        let module = place.work.join(".git/modules/group/sub");
        std::fs::create_dir_all(&module).unwrap();
        git(&module, &["init", "-q", "--bare"]);
        std::fs::write(module.join("config.worktree"), "").unwrap();
        let config = std::fs::read_to_string(module.join("config")).unwrap();
        let sandbox = place.sandbox(Default::default());
        let script = "cd .git/modules/group/sub; echo bad > config; echo bad > config.worktree
            echo bad > hooks/new; echo x > written; rm -f config; true";
        let (text, record) = sandbox.tool_bash_output(script, None, None).await.unwrap();
        let limits = record.confinement.unwrap().limits;
        if limits.contains(&Limit::GitConfigWritable) {
            println!("not run here: this machine cannot protect them: {limits:?}");
        } else {
            let now = std::fs::read_to_string(module.join("config")).unwrap();
            assert_eq!(now, config, "{text}");
            let now = std::fs::read_to_string(module.join("config.worktree")).unwrap();
            assert_eq!(now, "", "{text}");
            assert!(!module.join("hooks/new").exists() && module.join("written").exists());
            assert!(!limits.contains(&Limit::HookProgramsWritable), "{limits:?}");
        }
        std::os::unix::fs::symlink("kept", place.work.join("hook")).unwrap();
        let sandbox = place.sandbox(ConfinementSettings {
            protect: vec![place.work.join("hook")],
            ..Default::default()
        });
        let (_, record) = sandbox.tool_bash_output("true", None, None).await.unwrap();
        let limits = record.confinement.unwrap().limits;
        assert!(limits.contains(&Limit::HookProgramsWritable), "{limits:?}");
    }

    #[tokio::test]
    async fn settings_that_could_be_made_are_said_to_be_open_unless_they_cannot() {
        if !confines() {
            return;
        }
        let place = Place::new();
        let sandbox = place.sandbox(Default::default());
        let script = "mkdir .ish && echo x > .ish/settings; true";
        let (_, record) = sandbox.tool_bash_output(script, None, None).await.unwrap();
        let limits = record.confinement.unwrap().limits;
        let made = place.work.join(".ish/settings").exists();
        assert_eq!(limits.contains(&Limit::HookProgramsWritable), made);
        assert!(limits.contains(&Limit::GitConfigWritable), "{limits:?}");
    }

    /// The temporary folder goes when the session closed, the stored outputs stay, and the next call has one again.
    #[tokio::test]
    async fn the_temporary_folder_of_a_closed_session_is_removed() {
        if !confines() {
            return;
        }
        let place = Place::new();
        let id = format!("test-{}", uuid::Uuid::new_v4().simple());
        let sandbox = place
            .sandbox(Default::default())
            .with_session_output_dir(&id);
        let script = "echo \"$TMPDIR\"; echo x > \"$TMPDIR/left\"";
        let temp = sandbox.tool_bash(script, None, None).await.unwrap();
        let temp = PathBuf::from(temp.trim_end());
        assert!(temp.join("left").exists());
        LocalSandbox::remove_session_temp_dir(&id).unwrap();
        assert!(!temp.exists());
        let stored = std::fs::read_dir(temp.parent().unwrap()).unwrap().flatten();
        let outputs = stored.filter(|entry| entry.file_name().to_string_lossy().ends_with(".out"));
        assert_eq!(outputs.count(), 1);
        sandbox.tool_bash(script, None, None).await.unwrap();
        assert!(temp.join("left").exists());
        LocalSandbox::remove_session_output_dir(&id).unwrap();
        LocalSandbox::remove_session_temp_dir(&id).unwrap();
    }

    /// Another sandbox's stored outputs are not read, the sandbox's own are.
    #[tokio::test]
    async fn the_outputs_of_other_sandboxes_are_not_read() {
        if !confines() {
            return;
        }
        let (place, other) = (Place::new(), Place::new());
        let store = |sandbox: &LocalSandbox| {
            let file = sandbox.output_folder().unwrap().join("bash-stored.out");
            std::fs::write(&file, "stored\n").unwrap();
            file
        };
        let other = other.sandbox(Default::default());
        let theirs = store(&other);
        let sandbox = place.sandbox(Default::default());
        let own = store(&sandbox);
        let read = |file: std::path::PathBuf| {
            let (sandbox, command) = (&sandbox, format!("cat '{}'", file.display()));
            async move { sandbox.tool_bash(&command, None, None).await.unwrap() }
        };
        assert_eq!(read(own.clone()).await, "stored\n");
        assert!(!read(theirs).await.contains("stored\n"));
        let change = format!("echo x > '{}'", own.display());
        sandbox.tool_bash(&change, None, None).await.unwrap();
        assert_eq!(std::fs::read_to_string(own).unwrap(), "stored\n");
    }

    /// The rules an older kernel (its Landlock version) or one without mount namespaces gets hold as well.
    #[cfg(target_os = "linux")]
    #[test]
    fn older_kernels_rules_refuse_the_same_writes() {
        if !confines() {
            return;
        }
        let place = Place::new();
        let profile = ish_caps::SandboxProfile {
            write_roots: vec![place.work.to_str().unwrap().into()],
            network: SandboxNetworkPolicy::Deny,
            ..Default::default()
        };
        let full = confine::Confinement::plan(profile, &Default::default()).unwrap();
        for (abi, mounts) in [(2, false), (3, true), (5, false), (0, false)] {
            // A rename and no copy, which `mv` makes where a rename is refused.
            let script = "echo x > new; : > new; mkdir -p a b
                python3 -c 'import os; os.rename(\"new\", \"a/new\"); os.rename(\"a/new\", \"b/new\")'
                [ -e b/new ] && echo works
                echo bad > ../outside/kept; echo bad >> ../outside/kept; truncate -s 0 ../outside/kept
                mv ../outside/kept .; rm -f ../outside/kept";
            let args = ["-c".into(), script.into()];
            let shell = std::path::Path::new("/bin/bash");
            let output = full
                .limited_to(abi, mounts)
                .command(shell, &args, &place.work)
                .unwrap()
                .output()
                .unwrap();
            let errors = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.stdout, b"works\n", "{abi} {mounts}: {errors}");
            let kept = std::fs::read_to_string(place.outside.join("kept")).unwrap();
            assert_eq!(kept, "kept\n", "{abi} {mounts}: {errors}");
        }
        // The first version cannot allow that rename: it is no way to confine a command.
        let shell = std::path::Path::new("/bin/bash");
        let error = full.limited_to(1, false).command(shell, &[], &place.work);
        assert!(error.unwrap_err().contains("5.19"));
    }

    fn bash(sandbox: &LocalSandbox) -> Arc<dyn ish_data_plane::tool_backend::ToolBackend> {
        let mounted = sandbox.coding_tools(&Default::default());
        let mut tools = mounted.tools.into_iter();
        tools.find(|t| t.name() == "bash").unwrap()
    }

    fn session(sandbox: &Arc<confine::SessionSandbox>) -> Option<ish_caps::jobs::JobOwner> {
        Some(ish_caps::jobs::JobOwner {
            id: "a-session".into(),
            sandbox: Some(sandbox.clone()),
        })
    }

    /// A session's commands are confined as it says when each starts, those of a sandbox that has its own confinement
    /// as that says.
    #[tokio::test]
    async fn a_sessions_commands_are_confined_as_it_says_when_they_start() {
        if !confines() {
            return;
        }
        let place = Place::new();
        let sandbox = LocalSandbox::new(place.work.to_str().unwrap());
        let more = place.work.parent().unwrap().join("more");
        std::fs::create_dir(&more).unwrap();
        let now = Arc::new(confine::SessionSandbox::new(
            confine::SandboxMode::Off,
            vec![],
            false,
        ));
        let run = |sandbox: LocalSandbox, name: &'static str| {
            let owner = session(&now);
            async move {
                let command = format!("echo x > ../more/{name}; echo x > ../outside/{name}; true");
                let tool = bash(&sandbox);
                let call = tool.call(serde_json::json!({"command": command}));
                ish_caps::jobs::with_job_owner(owner, call).await.unwrap();
            }
        };
        let wrote = |name: &str| (more.join(name).exists(), place.outside.join(name).exists());
        now.set(confine::SandboxMode::Workspace, vec![more.clone()], false);
        run(sandbox.clone(), "confined").await;
        assert_eq!(wrote("confined"), (true, false));
        now.set(confine::SandboxMode::Off, vec![], false);
        run(sandbox.clone(), "off").await;
        assert_eq!(wrote("off"), (true, true));
        run(place.sandbox(Default::default()), "own").await;
        assert_eq!(wrote("own"), (false, false));
        // The other way a command starts.
        now.set(confine::SandboxMode::Workspace, vec![], false);
        let execute = sandbox.execute_process_async(
            "echo x > ../outside/executed".into(),
            std::time::Duration::from_secs(20),
            Default::default(),
        );
        let ran = ish_caps::jobs::with_job_owner(session(&now), execute).await;
        assert!(ran.unwrap().isolation_backend.is_some());
        assert!(!place.outside.join("executed").exists());
        // A folder that is gone holds up no command; a link in the place of one does.
        now.set(confine::SandboxMode::Workspace, vec![more.clone()], false);
        std::fs::remove_dir_all(&more).unwrap();
        run(sandbox.clone(), "gone").await;
        std::os::unix::fs::symlink(&place.outside, &more).unwrap();
        let tool = bash(&sandbox);
        let call = tool.call(serde_json::json!({"command": "true"}));
        let refused = ish_caps::jobs::with_job_owner(session(&now), call).await;
        assert!(refused.unwrap_err().contains("no longer the folder"));
    }

    /// `unconfined` runs one command outside its session's confinement, only when that command was let out.
    #[tokio::test]
    async fn a_command_runs_unconfined_only_when_it_is_let_out() {
        if !confines() {
            return;
        }
        let place = Place::new();
        let kept = || std::fs::read_to_string(place.outside.join("kept")).unwrap();
        let sandbox = LocalSandbox::new(place.work.to_str().unwrap());
        let command = "echo changed > ../outside/kept";
        let ask = |reason: &str| serde_json::json!({"command": command, "unconfined": true, "reason": reason});
        let now = Arc::new(confine::SessionSandbox::new(
            confine::SandboxMode::Off,
            vec![],
            false,
        ));
        let call = |sandbox: &LocalSandbox, arguments: serde_json::Value| {
            let tool = bash(sandbox);
            ish_caps::jobs::with_job_owner(session(&now), async move {
                let schema = tool.schema_json().unwrap().to_string();
                (schema.contains("unconfined"), tool.call(arguments).await)
            })
        };
        let workspace = confine::SandboxMode::Workspace;
        // Not offered and refused: where the session does not allow it, where nothing is confined, and where the
        // sandbox has confinement of its own.
        for (mode, may_ask, own) in [
            (workspace, false, false),
            (confine::SandboxMode::Off, true, false),
            (workspace, true, true),
        ] {
            now.set(mode, vec![], may_ask);
            now.let_out(command);
            let sandbox = if own {
                place.sandbox(Default::default())
            } else {
                sandbox.clone()
            };
            let (offered, result) = call(&sandbox, ask("needed")).await;
            assert!(!offered);
            assert!(result.unwrap_err().contains("unknown parameter"));
        }
        // Offered: refused when nobody let it out, or without a reason.
        now.set(workspace, vec![], true);
        let (offered, result) = call(&sandbox, ask("needed")).await;
        assert!(offered && result.unwrap_err().contains("nobody allowed"));
        now.let_out("true");
        assert!(call(&sandbox, ask("needed")).await.1.is_err());
        now.let_out(command);
        now.end_let_out();
        assert!(call(&sandbox, ask("needed")).await.1.is_err());
        now.let_out(command);
        assert!(call(&sandbox, ask(" ")).await.1.is_err());
        assert_eq!(kept(), "kept\n");
        // Let out, once; what does not ask stays confined.
        let plain = serde_json::json!({"command": command});
        let (_, text) = call(&sandbox, plain).await;
        assert!(text.unwrap().contains("`unconfined`"), "it says how to ask");
        assert_eq!(kept(), "kept\n");
        call(&sandbox, ask("needed")).await.1.unwrap();
        assert_eq!(kept(), "changed\n");
        assert!(call(&sandbox, ask("needed")).await.1.is_err());
    }

    /// Apple events reach no other application.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn osascript_cannot_drive_another_application() {
        if !confines() {
            return;
        }
        // Its own dictionary has the application's name; this it must ask the application.
        let script =
            "osascript -e 'tell application \"Finder\" to get name of startup disk' && echo reached";
        let place = Place::new();
        let sandbox = place.sandbox(Default::default());
        let text = sandbox.tool_bash(script, Some(30.0), None).await.unwrap();
        assert!(!text.contains("reached"), "{text}");
        assert!(text.contains("[exit code "), "{text}");
    }
}
