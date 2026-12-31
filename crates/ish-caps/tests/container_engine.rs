//! What only a real engine can show about containers as sandboxes. `ISH_TEST_ENGINES` names the engines to use, separated
//! by commas: `docker`, `docker-rootless`, `podman`, `podman-rootless`. Without it nothing is asked of an engine that may be here:
//!
//! * an engine that is not named is reported as "not run here";
//! * one that is named and does not answer, or runs as root although `-rootless` was asked, is a failure;
//! * with one that is named every check below has to pass; a check that cannot be made (no image, say) is a failure.
//!
//! `ISH_TEST_IMAGES` names the images, separated by commas; `debian:bookworm-slim` (`dash`) and `busybox:stable`
//! (`busybox sh`) by default. Run it alone and look at what it prints:
//! `cargo test -p ish-caps --test container_engine -- --nocapture`.
//!
//! It checks that a container is made as asked. It does not try to get out of one.
#![cfg(unix)]

use ish_caps::backend::{
    ContainerOptions, ContainerPlaces, EngineKind, Mount, SeparateSandbox, SeparateSettings,
    SANDBOX_GONE,
};
use ish_caps::jobs::with_job_owner;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn listed(variable: &str, otherwise: &str) -> Vec<String> {
    std::env::var(variable)
        .unwrap_or(otherwise.into())
        .split(',')
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .collect()
}

/// What the engine prints for `arguments`; panics when it fails.
fn ask(engine: &str, arguments: &[&str]) -> String {
    let done = Command::new(engine).args(arguments).output().unwrap();
    assert!(
        done.status.success(),
        "{engine} {arguments:?}: {}",
        String::from_utf8_lossy(&done.stderr)
    );
    String::from_utf8_lossy(&done.stdout).trim().to_string()
}

struct Bench {
    kind: EngineKind,
    image: String,
    records: tempfile::TempDir,
}

impl Bench {
    fn sandbox(&self, change: impl FnOnce(&mut ContainerOptions)) -> SeparateSandbox {
        let mut options = ContainerOptions::new(self.image.clone());
        options.engine = Some(self.kind);
        change(&mut options);
        let places = ContainerPlaces::new(options, &[])
            .unwrap()
            .with_records(self.records.path().to_path_buf());
        let settings = SeparateSettings {
            working_dir: places.options().working_dir.clone(),
            default_timeout: None,
            folders: Vec::new(),
        };
        SeparateSandbox::new(Arc::new(places), settings).unwrap()
    }

    /// The containers of this bench's own installation.
    fn containers(&self) -> Vec<String> {
        let own = std::fs::read_to_string(self.records.path().join("installation")).unwrap();
        let label = format!("label=io.github.ish-harness.installation={}", own.trim());
        ask(
            self.kind.name(),
            &["ps", "--all", "--filter", &label, "--format", "{{.Names}}"],
        )
        .lines()
        .map(str::to_string)
        .collect()
    }
}

async fn bash(sandbox: &SeparateSandbox, command: &str) -> String {
    sandbox
        .tool_bash(command, None, None)
        .await
        .unwrap_or_else(|error| panic!("{command}: {error}"))
}

async fn plain(bench: &Bench) {
    let sandbox = bench.sandbox(|_| {});
    assert_eq!(bash(&sandbox, "pwd").await, "/workspace\n");
    sandbox.tool_write("made/a.txt", "one\n").await.unwrap();
    assert_eq!(bash(&sandbox, "cat made/a.txt").await, "one\n");
    assert!(!Path::new("/workspace/made/a.txt").exists());
    let found = sandbox.tool_grep("one", ".", true).await.unwrap();
    assert!(found.contains("made/a.txt"), "{found}");
    let found = sandbox.tool_glob("**/*.txt", ".").await.unwrap();
    assert_eq!(found, "made/a.txt");
    // Closed as asked: seen from inside, by what the system says of the process and its network.
    let status = bash(&sandbox, "cat /proc/self/status").await;
    let says = |name: &str| {
        let line = status.lines().find(|line| line.starts_with(name));
        let value = line.and_then(|line| line.split(':').nth(1));
        value
            .unwrap_or_else(|| panic!("no {name}"))
            .trim()
            .to_string()
    };
    assert_eq!(u64::from_str_radix(&says("CapEff"), 16).unwrap(), 0);
    assert_eq!(u64::from_str_radix(&says("CapBnd"), 16).unwrap(), 0);
    assert_eq!(says("NoNewPrivs"), "1");
    assert_ne!(says("Uid").split_whitespace().next(), Some("0"));
    let links = bash(&sandbox, "tail -n +3 /proc/net/dev").await;
    assert!(
        links.lines().all(|line| line.trim().starts_with("lo:")),
        "{links}"
    );
    let variables = bash(&sandbox, "env").await;
    assert!(!variables.contains("CARGO"), "{variables}");
    assert_eq!(
        bash(&sandbox, "echo x >\"$HOME/x\" && echo ok").await,
        "ok\n"
    );
    // Processes whose parents ended are taken in.
    bash(&sandbox, "(sleep 0.2 &) ; (sleep 0.2 &)").await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let left = bash(&sandbox, "cat /proc/[0-9]*/stat 2>/dev/null").await;
    assert!(!left.contains(") Z "), "{left}");
    assert_eq!(sandbox.close().await, Vec::<String>::new());
    assert_eq!(bench.containers(), Vec::<String>::new());
}

/// A working folder the image does not have, some levels deep, and one it has for root alone: the user's own afterwards.
async fn folders(bench: &Bench) {
    for folder in ["/srv/of ours/deep", "/usr"] {
        let sandbox = bench.sandbox(|options| options.working_dir = folder.into());
        let text = "echo x >made && pwd && [ \"$(id -u)\" = \"$(ls -ldn . | tr -s ' ' | cut -d ' ' -f 3)\" ] && echo own";
        assert_eq!(bash(&sandbox, text).await, format!("{folder}\nown\n"));
        sandbox.close().await;
    }
}

async fn limits(bench: &Bench) {
    let sandbox = bench.sandbox(|options| {
        options.memory_bytes = 256 << 20;
        options.cpus = Some(0.5);
        options.max_processes = 64;
    });
    bash(&sandbox, "true").await;
    let names = bench.containers();
    assert_eq!(names.len(), 1);
    let question = "{{.HostConfig.Memory}} {{.HostConfig.PidsLimit}} {{.HostConfig.NanoCpus}} {{.HostConfig.Privileged}} {{.HostConfig.NetworkMode}}";
    let said = ask(
        bench.kind.name(),
        &["container", "inspect", "--format", question, &names[0]],
    );
    assert_eq!(said, "268435456 64 500000000 false none");
    sandbox.close().await;
}

async fn mounts(bench: &Bench) {
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(project.path().join(".git/hooks")).unwrap();
    std::fs::write(project.path().join(".git/config"), "[core]\n").unwrap();
    std::fs::write(project.path().join("mine"), "host\n").unwrap();
    let folder = tempfile::tempdir().unwrap();
    let notes = folder.path().join("a, \"b\" c");
    std::fs::create_dir(&notes).unwrap();
    std::fs::write(notes.join("n"), "note\n").unwrap();
    let sandbox = bench.sandbox(|options| {
        options.working_dir = "/project".into();
        options.mounts = vec![
            Mount {
                source: project.path().into(),
                target: "/project".into(),
                writable: true,
            },
            Mount {
                source: notes,
                target: "/notes".into(),
                writable: false,
            },
        ];
    });
    assert_eq!(bash(&sandbox, "cat mine /notes/n").await, "host\nnote\n");
    bash(&sandbox, "echo inside >made && echo more >>mine").await;
    // This user owns what the container made, and may change it.
    let made = project.path().join("made");
    assert_eq!(std::fs::read_to_string(&made).unwrap(), "inside\n");
    std::fs::OpenOptions::new()
        .append(true)
        .open(&made)
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(project.path().join("mine")).unwrap(),
        "host\nmore\n"
    );
    assert!(sandbox.tool_write("/notes/n", "x").await.is_err());
    assert!(sandbox.tool_write(".git/config", "x").await.is_err());
    assert_eq!(
        std::fs::read_to_string(project.path().join(".git/config")).unwrap(),
        "[core]\n"
    );
    sandbox.close().await;
}

async fn ending(bench: &Bench) {
    let sandbox = bench.sandbox(|_| {});
    let alive = "kill -0 $(cat pid) 2>/dev/null && echo alive || echo ended";
    let command = "sh -c 'echo $$ >pid; exec sleep 300'";
    let text = sandbox.tool_bash(command, Some(2.0), None).await.unwrap();
    assert!(text.contains("timed out after 2 s"), "{text}");
    assert_eq!(bash(&sandbox, alive).await, "ended\n");
    let work = sandbox.tool_bash(command, None, None);
    assert!(tokio::time::timeout(Duration::from_secs(3), work)
        .await
        .is_err());
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(bash(&sandbox, alive).await, "ended\n");
    let text = bash(&sandbox, "sleep 300 & echo $! >pid").await;
    assert!(text.contains("still running in the background"), "{text}");
    let jobs = sandbox.jobs().jobs().await;
    assert_eq!(jobs.len(), 1);
    sandbox.jobs().end_job(&jobs[0].id).await.unwrap();
    assert_eq!(bash(&sandbox, alive).await, "ended\n");
    sandbox.close().await;
}

async fn sessions(bench: &Bench) {
    let sandbox = bench.sandbox(|options| options.idle_timeout = Duration::from_secs(4));
    let owned = |who: &'static str, command: &'static str| {
        with_job_owner(Some(who.into()), sandbox.tool_bash(command, None, None))
    };
    let (one, two) = tokio::join!(owned("one", "echo 1 >a"), owned("two", "echo 2 >a"));
    one.unwrap();
    two.unwrap();
    assert_eq!(bench.containers().len(), 2);
    // Another one with the same options and records, as a later process has it, finds the container that is in use.
    let beside = bench.sandbox(|options| options.idle_timeout = Duration::from_secs(4));
    let read = beside.tool_bash("cat a", None, None);
    let read = with_job_owner(Some("one".into()), read).await;
    assert_eq!(read.unwrap(), "1\n");
    assert_eq!(bench.containers().len(), 2);
    drop(beside);
    // They stop by themselves and come back with their files.
    let started = Instant::now();
    let running = || {
        let question = "{{.State.Status}}";
        bench.containers().iter().any(|name| {
            ask(
                bench.kind.name(),
                &["container", "inspect", "--format", question, name],
            ) == "running"
        })
    };
    while running() {
        assert!(started.elapsed() < Duration::from_secs(60), "no idle stop");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert_eq!(owned("one", "cat a").await.unwrap(), "1\n");
    assert_eq!(owned("two", "cat a").await.unwrap(), "2\n");
    for name in bench.containers() {
        ask(bench.kind.name(), &["rm", "--force", &name]);
    }
    assert_eq!(
        owned("one", "cat a").await.unwrap_err().code(),
        Some(SANDBOX_GONE)
    );
    assert_eq!(owned("one", "ls").await.unwrap(), "");
    sandbox.close().await;
    assert_eq!(bench.containers(), Vec::<String>::new());
}

/// What the engine says about running without root; panics when it does not say.
fn rootless(kind: EngineKind) -> bool {
    match kind {
        EngineKind::Docker => {
            ask("docker", &["info", "--format", "{{.SecurityOptions}}"]).contains("name=rootless")
        }
        EngineKind::Podman => {
            ask(
                "podman",
                &["info", "--format", "{{.Host.Security.Rootless}}"],
            ) == "true"
        }
    }
}

async fn on(kind: EngineKind) {
    let engine = kind.name();
    let required = listed("ISH_TEST_ENGINES", "");
    let without_root = format!("{engine}-rootless");
    let must_be_rootless = required.contains(&without_root);
    if !must_be_rootless && !required.iter().any(|name| name == engine) {
        println!("not run here: ISH_TEST_ENGINES does not name {engine}");
        return;
    }
    if let Err(why) = match Command::new(engine).arg("info").output() {
        Ok(done) if done.status.success() => Ok(()),
        Ok(done) => Err(String::from_utf8_lossy(&done.stderr).trim().to_string()),
        Err(error) => Err(error.to_string()),
    } {
        panic!("ISH_TEST_ENGINES names {engine}, which does not answer: {why}");
    }
    let rootless = rootless(kind);
    assert!(
        rootless || !must_be_rootless,
        "ISH_TEST_ENGINES names {without_root}, and this {engine} runs as root"
    );
    println!(
        "{engine}: {}",
        if rootless { "without root" } else { "as root" }
    );
    let images = listed("ISH_TEST_IMAGES", "debian:bookworm-slim,busybox:stable");
    assert!(!images.is_empty(), "ISH_TEST_IMAGES names no image");
    for image in images {
        let bench = Bench {
            kind,
            image: image.clone(),
            records: tempfile::tempdir().unwrap(),
        };
        plain(&bench).await;
        println!("{engine} {image}: tools inside, no capability, no network, own user, no host variable, no process left unreaped");
        folders(&bench).await;
        println!("{engine} {image}: a working folder the image does not have, or has for root, is the user's");
        limits(&bench).await;
        println!("{engine} {image}: memory, processor and process limits as asked");
        mounts(&bench).await;
        println!("{engine} {image}: a writable mount keeps its owner, read-only and protected paths refuse a write");
        ending(&bench).await;
        println!("{engine} {image}: timeout, cancel and ending a job end the process inside");
        sessions(&bench).await;
        println!("{engine} {image}: sessions apart, idle stop with files kept, a removed container is told, all removed at the end");
    }
}

#[tokio::test]
async fn with_docker() {
    on(EngineKind::Docker).await;
}

#[tokio::test]
async fn with_podman() {
    on(EngineKind::Podman).await;
}

/// A name nobody looks for would require nothing.
#[test]
fn the_required_engines_are_ones_this_looks_for() {
    for name in listed("ISH_TEST_ENGINES", "") {
        assert!(
            ["docker", "docker-rootless", "podman", "podman-rootless"].contains(&name.as_str()),
            "ISH_TEST_ENGINES names '{name}', which is no engine this test knows"
        );
    }
}
