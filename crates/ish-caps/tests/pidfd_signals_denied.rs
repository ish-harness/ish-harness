//! A container whose seccomp filter allows `pidfd_open` and denies `pidfd_send_signal`: jobs are still tracked and
//! ended, with plain signals after a look at the start time. A binary of its own with one test: the filter is
//! inherited by every thread and process the test starts, the supervisor included.
#![cfg(target_os = "linux")]

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_caps::jobs::{procid, CallRequest, JobController, JobsConfig};
use std::time::Duration;

fn deny_pidfd_signals() {
    // Load the call's number; the next instruction applies when it is `pidfd_send_signal`.
    let step = |code: u32, jt: u8, jf: u8, k: u32| libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    };
    let mut steps = [
        step(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0, 0),
        step(
            libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K,
            0,
            1,
            libc::SYS_pidfd_send_signal as u32,
        ),
        step(
            libc::BPF_RET | libc::BPF_K,
            0,
            0,
            libc::SECCOMP_RET_ERRNO | libc::EPERM as u32,
        ),
        step(libc::BPF_RET | libc::BPF_K, 0, 0, libc::SECCOMP_RET_ALLOW),
    ];
    let program = libc::sock_fprog {
        len: steps.len() as u16,
        filter: steps.as_mut_ptr(),
    };
    // SAFETY: `program` and its steps live through the call, which copies them.
    unsafe {
        assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
        assert_eq!(
            libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program),
            0,
            "{}",
            std::io::Error::last_os_error()
        );
    }
}

#[test]
fn jobs_are_tracked_and_ended_where_signals_through_pidfds_are_denied() {
    let shell = ish_caps::shell::resolve_shell();
    assert!(shell.to_string_lossy().contains("bash"), "bash is missing");
    deny_pidfd_signals();

    let mut child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let start = procid::start_time(child.id()).unwrap();
    let another = procid::signal_if_same(child.id(), start + 1, libc::SIGKILL);
    assert_eq!(another, procid::Sent::Gone);
    let sent = procid::signal_if_same(child.id(), start, libc::SIGKILL);
    if sent != procid::Sent::Yes {
        let _ = child.kill();
    }
    child.wait().unwrap();
    assert_eq!(sent, procid::Sent::Yes);

    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = JobsConfig::new(dir.path().join("jobs"), false);
        cfg.cache_dir = Some(dir.path().join("cache"));
        cfg.runtime_dir = Some(dir.path().to_path_buf());
        let jobs = JobController::new(cfg);
        // A job that left the call's session: only the supervisor's own look at the processes finds it.
        let mut request = CallRequest::bash(
            "c1",
            "setsid sleep 61 > /dev/null 2>&1 & sleep 0.5",
            shell,
            dir.path(),
            dir.path().join("c1.out"),
        );
        request.timeout = Some(Duration::from_secs(20));
        let outcome = jobs.run_call(request).await.unwrap();
        assert_eq!(outcome.jobs.len(), 1, "{:?}", outcome.jobs);
        let job = &outcome.jobs[0];
        assert!(!job.procs.is_empty());
        jobs.end_job(&job.id).await.unwrap();
        for (pid, start) in &job.procs {
            assert!(!procid::may_be_alive(*pid, *start), "{pid} still runs");
        }
    });
}
