//! Windows: every way of ending a shell that may still be starting first holds another shell
//! (`src/jobs/runtime_hold.rs`), whatever the timing. The trace of the test hooks tells: `held` once a second
//! shell has started, `end` right before processes are ended.
//!
//! The shell here loops over a builtin: it never writes and never starts a program, so nothing shows that it has
//! started. One test, because the trace of the ends ish makes itself is set in this process's environment. It
//! fails with `ISH_SUPERVISOR_TEST_NO_HOLD=1`.
#![cfg(windows)]

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_caps::jobs::{procid, CallRequest, JobController, JobsConfig};
use ish_caps::mcp::transports::NativeMcpClient;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const TRACE: &str = "ISH_SUPERVISOR_TEST_HOLD_TRACE";
const NO_HOLD: &str = "ISH_SUPERVISOR_TEST_NO_HOLD";
const LOOP: &str = "while :; do :; done";

#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    Cancel,
    Drop,
    Timeout,
    /// The sandbox is closed. (`end_all` ends only calls that have returned or whose caller is gone.)
    Unowned,
    FinishRun,
    CloseSession,
    LostSupervisor,
}

async fn until(what: &str, done: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < end, "{what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Waits for the first end in `trace`: a shell must have been held before it.
async fn held_first(what: &str, trace: &Path) {
    let read = || std::fs::read_to_string(trace).unwrap_or_default();
    until(&format!("{what}: nothing was ended"), || {
        read().lines().any(|l| l == "end")
    })
    .await;
    let lines = read();
    assert_eq!(lines.lines().next(), Some("held"), "{what}: {lines:?}");
}

async fn end_a_call(dir: &Path, how: End) {
    let what = format!("{how:?}");
    let trace = dir.join(format!("{what}.trace"));
    std::env::set_var(TRACE, &trace);
    let mut cfg = JobsConfig::new(dir.join("jobs"), false);
    cfg.supervisor_override = None;
    cfg.cache_dir = Some(dir.join("cache"));
    let hooks = &mut cfg.test_hooks.supervisor_env;
    hooks.push((TRACE.into(), trace.to_string_lossy().into_owned()));
    if std::env::var_os(NO_HOLD).is_some() {
        hooks.push((NO_HOLD.into(), "1".into()));
    }
    let c = JobController::new(cfg);
    let shell = ish_caps::shell::resolve_shell();
    let mut r = CallRequest::bash(&what, LOOP, shell, dir, dir.join(format!("{what}.out")));
    r.run_id = Some("run".into());
    r.timeout = Some(Duration::from_secs(if how == End::Timeout {
        1
    } else {
        120
    }));
    let call = tokio::spawn({
        let c = c.clone();
        async move { c.run_call(r).await }
    });
    until(&format!("{what}: the call never started"), || {
        !c.supervisors().is_empty()
    })
    .await;
    match how {
        End::Cancel => c.cancel_call(&what).await,
        End::Drop => call.abort(),
        End::Timeout => {}
        End::Unowned => drop(c.end_unowned().await),
        End::FinishRun => drop(c.finish_run("run", false).await),
        End::CloseSession => drop(c.close_session().await),
        End::LostSupervisor => {
            let (pid, start) = c.supervisors()[0];
            procid::terminate_if_same(pid, start);
        }
    }
    held_first(&what, &trace).await;
    let _ = tokio::time::timeout(Duration::from_secs(30), call)
        .await
        .unwrap_or_else(|_| panic!("{what}: the call never returned"));
    c.close_session().await;
}

/// How the shell of an MCP server is started.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Server {
    /// It is the server.
    Shell,
    /// By a batch file, which `cmd.exe` runs and which waits for it.
    Launched,
    /// By a batch file that has exited: only what it started is left to end.
    LauncherGone,
}

/// Whether no `cmd.exe` that this process started runs.
fn launcher_gone() -> bool {
    let query = format!(
        "@(Get-CimInstance Win32_Process -Filter \"ParentProcessId={} AND Name='cmd.exe'\" -ErrorAction Stop).Count",
        std::process::id()
    );
    let output = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &query])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).trim() == "0"
}

/// A stdio MCP server that is a shell and never answers: its client is dropped while it starts the server, or
/// gives up on it and closes it.
async fn end_a_server(dir: &Path, dropped: bool, server: Server) {
    let what = format!(
        "a {} {server:?} server",
        if dropped { "dropped" } else { "closed" }
    );
    let trace = dir.join(format!("{what}.trace"));
    let pid_file: PathBuf = dir.join(format!("{what}.pid"));
    std::env::set_var(TRACE, &trace);
    let command = format!(
        "read -r p < /proc/$$/winpid; echo $p > '{}'; {LOOP}",
        pid_file.to_string_lossy().replace('\\', "/")
    );
    let shell = ish_caps::shell::resolve_shell();
    let command = if server == Server::Shell {
        vec![shell.to_string_lossy().into_owned(), "-c".into(), command]
    } else {
        // A script file and a batch file, as quoting does not survive `cmd.exe`. Nor would a `%` in their folder's
        // name, or a letter that the console's code page lacks.
        let script = dir.join(format!("{what}.sh"));
        std::fs::write(&script, command).unwrap();
        let batch = dir.join(format!("{what}.cmd"));
        let line = format!(
            "@{}\"{}\" \"{}\"\r\n",
            if server == Server::LauncherGone {
                "start \"\" /b "
            } else {
                ""
            },
            shell.display(),
            script.to_string_lossy().replace('\\', "/")
        );
        std::fs::write(&batch, line).unwrap();
        vec![batch.to_string_lossy().into_owned()]
    };
    let limit = if dropped { 120.0 } else { 1.0 };
    let start = tokio::spawn(NativeMcpClient::start_stdio(command, None, None, limit));
    let pid = || -> Option<u32> {
        let text = std::fs::read_to_string(&pid_file).ok()?;
        text.trim().parse().ok()
    };
    until(&format!("{what} never started"), || pid().is_some()).await;
    let pid = pid().unwrap();
    let began = procid::start_time(pid);
    if dropped {
        if server == Server::LauncherGone {
            until(&format!("{what}: the launcher still runs"), launcher_gone).await;
        }
        start.abort();
        assert!(start.await.is_err());
    } else {
        // A slow launcher may still run here: that takes the other path, which must hold a shell too.
        assert!(start.await.unwrap().is_err(), "it never answers");
    }
    held_first(&what, &trace).await;
    until(&format!("{what} still runs"), || {
        began.is_none() || procid::start_time(pid) != began
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn every_way_of_ending_a_starting_shell_holds_another_first() {
    let shell = ish_caps::shell::resolve_shell();
    if !shell.to_string_lossy().contains("bash") {
        assert!(std::env::var_os("CI").is_none(), "bash is missing");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    for how in [
        End::Cancel,
        End::Drop,
        End::Timeout,
        End::Unowned,
        End::FinishRun,
        End::CloseSession,
        End::LostSupervisor,
    ] {
        end_a_call(dir.path(), how).await;
    }
    for server in [Server::Shell, Server::Launched, Server::LauncherGone] {
        for dropped in [true, false] {
            end_a_server(dir.path(), dropped, server).await;
        }
    }
}
