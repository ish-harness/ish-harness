//! A sandbox's CPU and memory limits on a `bash` call: applied to each process of the call (Unix: `setrlimit`;
//! Windows: the call's Job Object), or, when the sandbox requires them and they cannot be applied, the call
//! fails with "could not apply the resource limits"; the same under the supervisor and under process-group
//! control. The memory limit is each process's address space on Linux and its committed memory on Windows;
//! macOS cannot hold a process to one, so there it is one of the limits that cannot be applied.
//!
//! Its own test binary: the Unix test lowers this process's hard CPU limit.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_caps::jobs::{CallRequest, JobController, JobsConfig};
use std::time::Duration;

struct Env {
    dir: tempfile::TempDir,
    #[cfg(unix)]
    short: std::path::PathBuf,
}

impl Drop for Env {
    fn drop(&mut self) {
        #[cfg(unix)]
        let _ = std::fs::remove_dir_all(&self.short);
    }
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    let short = {
        // its own folder for each test: the first to end removes only what it used
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::path::PathBuf::from(format!("/tmp/ish-bl-{}-{n}", std::process::id()))
    };
    #[cfg(unix)]
    let _ = std::fs::create_dir_all(&short);
    Env {
        dir,
        #[cfg(unix)]
        short,
    }
}

fn controller(e: &Env, process_group: bool) -> JobController {
    JobController::new(config(e, process_group))
}

fn config(e: &Env, process_group: bool) -> JobsConfig {
    let mut cfg = JobsConfig::new(e.dir.path().join("jobs"), false);
    cfg.supervisor_override = None;
    cfg.cache_dir = Some(e.dir.path().join("cache"));
    #[cfg(unix)]
    {
        cfg.runtime_dir = Some(e.short.clone());
    }
    cfg.test_hooks.supervisor_unavailable = process_group;
    cfg
}

/// The ways a call runs here: under the supervisor and, on Unix, under process-group control.
fn paths() -> &'static [bool] {
    if cfg!(unix) {
        &[false, true]
    } else {
        &[false]
    }
}

/// A process that uses more CPU time than the sandbox's limit is ended by the OS, on every OS and path: the
/// call returns long before its own timeout, and not with success.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cpu_limit_ends_a_process_that_uses_more() {
    let e = env();
    for &process_group in paths() {
        let c = controller(&e, process_group);
        let r = req(
            &e,
            &format!("spin{process_group}"),
            "while :; do :; done",
            1,
            true,
        );
        let done = c.run_call(r).await.unwrap();
        assert!(
            !done.timed_out && done.exit_code != Some(0),
            "process group {process_group}: {:?} {:?} {}",
            done.exit_code,
            done.signal,
            done.timed_out
        );
        // Within the limit: the call runs to its end.
        let r = req(&e, &format!("ok{process_group}"), "echo ran", 30, true);
        let out = r.output_path.clone();
        let done = c.run_call(r).await.unwrap();
        assert_eq!(done.exit_code, Some(0), "process group {process_group}");
        assert_eq!(std::fs::read_to_string(&out).unwrap().trim(), "ran");
    }
}

/// A process that asks for more memory than the sandbox's limit does not get it (Linux and Windows): the shell
/// cannot hold a text larger than the limit, and one within it runs.
#[cfg(any(target_os = "linux", windows))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_memory_limit_refuses_a_process_more_memory() {
    const LIMIT: u64 = 192 << 20;
    const TEXT: u64 = 200_000_000;
    let e = env();
    for &process_group in paths() {
        let c = controller(&e, process_group);
        let command = format!("x=$(head -c {TEXT} /dev/zero | tr '\\0' x); echo ${{#x}}");
        let mut r = req(&e, &format!("big{process_group}"), &command, 0, true);
        r.cpu_seconds = None;
        r.memory_bytes = Some(LIMIT);
        let out = r.output_path.clone();
        let done = c.run_call(r).await.unwrap();
        let printed = std::fs::read_to_string(&out).unwrap_or_default();
        assert!(
            done.exit_code != Some(0) && !printed.contains(&TEXT.to_string()),
            "process group {process_group}: {:?}, printed {printed:.200}",
            done.exit_code
        );
        let mut r = req(&e, &format!("small{process_group}"), "echo ran", 0, true);
        r.cpu_seconds = None;
        r.memory_bytes = Some(LIMIT);
        let out = r.output_path.clone();
        let done = c.run_call(r).await.unwrap();
        assert_eq!(done.exit_code, Some(0), "process group {process_group}");
        assert_eq!(std::fs::read_to_string(&out).unwrap().trim(), "ran");
    }
}

/// macOS cannot hold a process to a memory limit (it refuses an address-space limit below the address space
/// every process already has). On both paths a limit the sandbox requires fails the call, saying so, before
/// the shell runs; with one it does not require, the call runs.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_memory_limit_on_macos_fails_the_call_only_when_required() {
    const LIMIT: u64 = 192 << 20;
    let e = env();
    for &process_group in paths() {
        let c = controller(&e, process_group);
        let mut r = req(&e, &format!("must{process_group}"), "echo ran", 0, true);
        r.cpu_seconds = None;
        r.memory_bytes = Some(LIMIT);
        let out = r.output_path.clone();
        let error = match c.run_call(r).await {
            Err(error) => error.to_string(),
            Ok(done) => panic!(
                "process group {process_group}: the call ran: {:?}",
                done.exit_code
            ),
        };
        assert!(
            error.contains(
                "could not apply the resource limits: macOS cannot limit a process's memory"
            ),
            "process group {process_group}: {error}"
        );
        assert!(!out.exists() || std::fs::read_to_string(&out).unwrap().is_empty());
        let mut r = req(&e, &format!("may{process_group}"), "echo ran", 0, false);
        r.cpu_seconds = None;
        r.memory_bytes = Some(LIMIT);
        let out = r.output_path.clone();
        let done = c.run_call(r).await.unwrap();
        assert_eq!(done.exit_code, Some(0), "process group {process_group}");
        assert_eq!(std::fs::read_to_string(&out).unwrap().trim(), "ran");
    }
}

/// Runs `echo ran` as the sandbox's shell does, with a CPU and a memory limit that are each required or not:
/// what it printed and the warnings, or the error.
async fn through_the_launcher(
    c: &JobController,
    e: &Env,
    id: &str,
    limits: ish_caps::os_sandbox::ProcessLimits,
) -> Result<(String, Vec<String>), String> {
    use ish_caps::shell::{ShellCallRequest, ShellLauncher};
    let output_path = e.dir.path().join(format!("{id}.out"));
    let outcome = ish_caps::jobs::SupervisorLauncher::from_controller(c.clone())
        .run(ShellCallRequest {
            call_id: id.into(),
            shell: ish_caps::shell::resolve_shell(),
            command: "echo ran".into(),
            cwd: e.dir.path().to_path_buf(),
            env: std::env::vars().collect(),
            timeout: Duration::from_secs(30),
            limits,
            output_path: output_path.clone(),
            background_log_path: e.dir.path().join("jobs").join(format!("{id}.log")),
            confinement: None,
        })
        .await?;
    Ok((
        std::fs::read_to_string(&output_path).unwrap().trim().into(),
        outcome.warnings.into_iter().map(|(kind, _)| kind).collect(),
    ))
}

/// Each limit is required or not on its own: a memory limit that is not required does not fail a call because
/// the CPU limit is required. On an OS that cannot limit memory (macOS; elsewhere forced by the test hook) it
/// is left out and the call says so; a required one fails the call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_memory_limit_that_is_not_required_never_fails_the_call() {
    let e = env();
    let limits = |strict_memory| ish_caps::os_sandbox::ProcessLimits {
        cpu_time_seconds: Some(30),
        memory_bytes: Some(192 << 20),
        strict_cpu: true,
        strict_memory,
    };
    let hooked: &[bool] = if cfg!(unix) { &[false, true] } else { &[false] };
    for &process_group in paths() {
        for &hook in hooked {
            let mut cfg = config(&e, process_group);
            cfg.test_hooks.memory_unlimitable = hook;
            let c = JobController::new(cfg);
            let unlimitable = hook || cfg!(target_os = "macos");
            let id = format!("may{process_group}{hook}");
            let (printed, warnings) = through_the_launcher(&c, &e, &id, limits(false))
                .await
                .unwrap();
            assert_eq!(printed, "ran");
            assert_eq!(
                warnings.contains(&"memory_limit_unavailable".to_string()),
                unlimitable,
                "{id}: {warnings:?}"
            );
            let id = format!("must{process_group}{hook}");
            let required = through_the_launcher(&c, &e, &id, limits(true)).await;
            match required {
                Err(error) => assert!(
                    unlimitable && error.contains("macOS cannot limit a process's memory"),
                    "{id}: {error}"
                ),
                Ok((printed, _)) => assert!(!unlimitable && printed == "ran", "{id}: {printed}"),
            }
        }
    }
}

fn req(e: &Env, id: &str, command: &str, cpu: u64, strict: bool) -> CallRequest {
    let mut r = CallRequest::bash(
        id,
        command,
        ish_caps::shell::resolve_shell(),
        e.dir.path(),
        e.dir.path().join(format!("{id}.out")),
    );
    r.timeout = Some(Duration::from_secs(30));
    r.cpu_seconds = Some(cpu);
    r.strict_cpu = strict;
    r.strict_memory = strict;
    r
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_required_limit_that_cannot_be_set_fails_the_call_on_every_path() {
    // Raising a limit above its hard limit is refused (for a process without the privilege to raise it). Root has it,
    // so for root this test runs again in a process of its own that has given up being root.
    const UNPRIVILEGED: &str = "ISH_TEST_WITHOUT_ROOT";
    if std::env::var_os(UNPRIVILEGED).is_some() {
        // The folder of its own that stands for the user's was made by root: it goes along, as the supervisor is
        // extracted below it.
        let home = std::env::var_os("ISH_TEST_HOME").expect("the test program's own home");
        std::os::unix::fs::chown(home, Some(65534), Some(65534)).unwrap();
        assert_eq!(
            unsafe { libc::setgid(65534) },
            0,
            "cannot leave root's group"
        );
        assert_eq!(
            unsafe { libc::setuid(65534) },
            0,
            "cannot leave root: no user 65534"
        );
    } else if unsafe { libc::geteuid() } == 0 {
        let name = "a_required_limit_that_cannot_be_set_fails_the_call_on_every_path";
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--test-threads=1", "--nocapture"])
            .env(UNPRIVILEGED, "1")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stdout);
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "{}\n{said}\n{errors}",
            output.status
        );
        assert!(said.contains("1 passed"), "{said}");
        return;
    }
    const HARD: u64 = 1_000_000;
    let mut now = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_CPU, &mut now) }, 0);
    let lower = libc::rlimit {
        rlim_cur: now.rlim_cur.min(HARD as libc::rlim_t),
        rlim_max: now.rlim_max.min(HARD as libc::rlim_t),
    };
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_CPU, &lower) }, 0);
    let raised = libc::rlimit {
        rlim_cur: lower.rlim_cur,
        rlim_max: (HARD * 2) as libc::rlim_t,
    };
    assert_ne!(
        unsafe { libc::setrlimit(libc::RLIMIT_CPU, &raised) },
        0,
        "run without the privilege to raise a hard limit"
    );
    let e = env();
    for process_group in [false, true] {
        let label = if process_group {
            "process group"
        } else {
            "supervisor"
        };
        let c = controller(&e, process_group);
        // Applied.
        let r = req(&e, &format!("ok{process_group}"), "ulimit -t", 100, true);
        let out = r.output_path.clone();
        let done = c.run_call(r).await;
        assert!(done.is_ok(), "{label}: {:?}", done.err());
        let printed = std::fs::read_to_string(&out).unwrap();
        assert_eq!(printed.trim(), "100", "{label}");
        // Required and refused: the call fails.
        let r = req(
            &e,
            &format!("no{process_group}"),
            "echo ran",
            HARD * 2,
            true,
        );
        let out = r.output_path.clone();
        let done = c.run_call(r).await;
        let ran = std::fs::read_to_string(&out).unwrap_or_default();
        match done {
            Err(error) => assert!(
                error
                    .to_string()
                    .contains("could not apply the resource limits: "),
                "{label}: {error}"
            ),
            Ok(o) => panic!("{label}: the call ran: {:?}, printed {ran:?}", o.exit_code),
        }
        assert!(!ran.contains("ran"), "{label}: printed {ran:?}");
        // The memory limit being required does not make the CPU limit required.
        let limits = ish_caps::os_sandbox::ProcessLimits {
            cpu_time_seconds: Some(HARD * 2),
            memory_bytes: Some(1 << 30),
            strict_cpu: false,
            strict_memory: true,
        };
        let id = format!("mixed{process_group}");
        let mixed = through_the_launcher(&c, &e, &id, limits).await;
        if !cfg!(target_os = "macos") {
            assert_eq!(mixed.map(|m| m.0), Ok("ran".to_string()), "{label}");
        }
        // Not required: refused, and the call runs.
        let r = req(
            &e,
            &format!("lax{process_group}"),
            "echo ran",
            HARD * 2,
            false,
        );
        let out = r.output_path.clone();
        let done = c.run_call(r).await;
        assert!(done.is_ok(), "{label}: {:?}", done.err());
        assert_eq!(
            std::fs::read_to_string(&out).unwrap().trim(),
            "ran",
            "{label}"
        );
    }
}

/// The CPU limit on Windows is on a process's whole CPU time, as on Unix, which the supervisor holds it to
/// itself (the Job Object's limit counts user-mode time only): with the Job Object's limit left out through
/// the supervisor's test switch, a process that uses more is still ended, long before the call's timeout.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cpu_limit_on_windows_is_held_by_the_supervisor_on_kernel_and_user_time() {
    let e = env();
    let mut cfg = JobsConfig::new(e.dir.path().join("jobs"), false);
    cfg.supervisor_override = None;
    cfg.cache_dir = Some(e.dir.path().join("cache"));
    cfg.test_hooks.supervisor_env =
        vec![("ISH_SUPERVISOR_TEST_JOB_CPU_LIMIT_OFF".into(), "1".into())];
    let c = JobController::new(cfg);
    let done = c
        .run_call(req(&e, "spin", "while :; do :; done", 1, true))
        .await
        .unwrap();
    assert!(
        !done.timed_out && done.exit_code != Some(0),
        "{:?} {:?} {}",
        done.exit_code,
        done.signal,
        done.timed_out
    );
    let r = req(&e, "ok", "echo ran", 30, true);
    let out = r.output_path.clone();
    let done = c.run_call(r).await.unwrap();
    assert_eq!(done.exit_code, Some(0));
    assert_eq!(std::fs::read_to_string(&out).unwrap().trim(), "ran");
}

/// Windows refusing the limits on the call's Job Object (forced by the supervisor's test hook): a required
/// limit fails the call and the shell never runs; one that is not required is left unset and the call runs.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_required_limit_that_windows_refuses_fails_the_call() {
    let e = env();
    let mut cfg = JobsConfig::new(e.dir.path().join("jobs"), false);
    cfg.supervisor_override = None;
    cfg.cache_dir = Some(e.dir.path().join("cache"));
    cfg.test_hooks.supervisor_env = vec![("ISH_SUPERVISOR_TEST_LIMITS_REFUSED".into(), "1".into())];
    let c = JobController::new(cfg);
    let r = req(&e, "strict", "echo ran", 100, true);
    let out = r.output_path.clone();
    let done = c.run_call(r).await;
    let ran = std::fs::read_to_string(&out).unwrap_or_default();
    match done {
        Err(error) => assert!(
            error
                .to_string()
                .contains("could not apply the resource limits: "),
            "{error}"
        ),
        Ok(o) => panic!("the call ran: {:?}, printed {ran:?}", o.exit_code),
    }
    assert!(!ran.contains("ran"));
    let r = req(&e, "lax", "echo ran", 100, false);
    let out = r.output_path.clone();
    let done = c.run_call(r).await;
    assert!(done.is_ok(), "{:?}", done.err());
    assert_eq!(std::fs::read_to_string(&out).unwrap().trim(), "ran");
}
