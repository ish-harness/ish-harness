//! Host control of jobs when the supervisor cannot be asked: one that cannot be reached is replaced by the
//! recorded identities, one that does not answer in time changes nothing until a job is ended through its
//! identities, and a process that cannot be looked at is never taken for gone.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

#[allow(unused_imports)]
use ish_caps::jobs::{
    procid, CallRequest, JobController, JobError, JobInfo, JobState, JobsConfig, PersistedCall,
    Tracking,
};
#[cfg(unix)]
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[allow(dead_code)]
/// These tests need bash. Without one they fail and say so: a test that returned would pass having checked
/// nothing.
fn have_shell() -> bool {
    let s = ish_caps::shell::resolve_shell();
    assert!(
        s.is_file() && s.to_string_lossy().contains("bash"),
        "no bash was found for this test (looked up: {})",
        s.display()
    );
    true
}

#[allow(dead_code)]
struct Env {
    dir: tempfile::TempDir,
    cfg: JobsConfig,
}

#[allow(dead_code)]
fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = JobsConfig::new(dir.path().join("jobs"), false);
    cfg.supervisor_override = None;
    cfg.cache_dir = Some(dir.path().join("cache"));
    #[cfg(unix)]
    {
        // Short socket folder: macOS temp paths are long.
        let short = PathBuf::from(format!("/tmp/ish-jc-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&short);
        remove_at_exit(&short);
        cfg.runtime_dir = Some(short);
    }
    Env { dir, cfg }
}

/// Removes this test process's socket folder when the process exits: its tests are over then, and what is
/// still in it are the sockets of supervisors the tests killed.
#[cfg(unix)]
#[allow(dead_code)]
fn remove_at_exit(dir: &std::path::Path) {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    extern "C" {
        fn atexit(f: extern "C" fn()) -> i32;
    }
    extern "C" fn remove() {
        if let Some(dir) = DIR.get() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
    if DIR.set(dir.to_path_buf()).is_ok() {
        unsafe { atexit(remove) };
    }
}

#[allow(dead_code)]
fn req(e: &Env, id: &str, command: &str) -> CallRequest {
    let mut r = CallRequest::bash(
        id,
        command,
        ish_caps::shell::resolve_shell(),
        e.dir.path(),
        e.dir.path().join(format!("{id}.out")),
    );
    r.timeout = Some(Duration::from_secs(20));
    r
}

/// Ends, when dropped, every process the test started: the recorded processes of its jobs (by identity) and
/// the supervisor, which it first lets run again if it was stopped.
#[allow(dead_code)]
#[derive(Default)]
struct Cleanup {
    procs: Vec<(u32, u64)>,
    supervisor: Option<(u32, u64)>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        for (pid, start) in self.procs.iter().chain(self.supervisor.iter()) {
            #[cfg(unix)]
            if procid::start_time(*pid) == Some(*start) {
                unsafe {
                    libc::kill(*pid as i32, libc::SIGCONT);
                    libc::kill(*pid as i32, libc::SIGKILL);
                }
            }
            #[cfg(windows)]
            {
                win::resume(*pid);
                let _ = procid::terminate_if_same(*pid, *start);
            }
        }
    }
}

#[allow(dead_code)]
async fn wait_until(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for: {what}");
}

/// Stops (Unix `SIGSTOP`; Windows: suspends) the supervisor: it still holds its socket or pipe but answers
/// nothing.
#[allow(dead_code)]
fn stop(pid: u32) {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as i32, libc::SIGSTOP);
    }
    #[cfg(windows)]
    win::suspend(pid);
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn CloseHandle(h: *mut c_void) -> i32;
    }
    #[link(name = "ntdll")]
    extern "system" {
        fn NtSuspendProcess(h: *mut c_void) -> i32;
        fn NtResumeProcess(h: *mut c_void) -> i32;
    }
    const PROCESS_SUSPEND_RESUME: u32 = 0x0800;

    fn with(pid: u32, f: unsafe extern "system" fn(*mut c_void) -> i32) {
        unsafe {
            let h = OpenProcess(PROCESS_SUSPEND_RESUME, 0, pid);
            if !h.is_null() {
                f(h);
                CloseHandle(h);
            }
        }
    }

    pub fn suspend(pid: u32) {
        with(pid, NtSuspendProcess);
    }

    pub fn resume(pid: u32) {
        with(pid, NtResumeProcess);
    }
}

/// A supervisor that does not answer (stopped, yet holding its socket or pipe): looks at the job change nothing,
/// and `end_job` ends it through its processes' identities. The result, the listing and the event agree that
/// it exited, ended by ish; never `running` with a signal.
#[tokio::test(flavor = "multi_thread")]
async fn a_job_ended_through_its_identity_while_its_supervisor_does_not_answer_is_exited() {
    if !have_shell() {
        return;
    }
    let e = env();
    let c = JobController::new(e.cfg.clone());
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = events.clone();
    c.set_event_sink(move |ev| log.lock().unwrap().push(ev));
    let mut cleanup = Cleanup::default();
    let out = c
        .run_call(req(&e, "c1", "sleep 300 > /dev/null 2>&1 &"))
        .await
        .unwrap();
    let saved = c.persisted();
    cleanup.supervisor = Some((saved[0].supervisor_pid, saved[0].supervisor_start));
    assert_eq!(out.jobs.len(), 1, "{:?}", out.jobs);
    let job = out.jobs[0].clone();
    cleanup.procs.extend(job.procs.iter().copied());
    assert!(!job.procs.is_empty(), "{job:?}");
    stop(saved[0].supervisor_pid);
    let ended = c.end_job(&job.id).await.unwrap();
    assert_eq!(ended.state, JobState::Exited, "{ended:?}");
    assert_eq!(ended.signal, Some(9), "{ended:?}");
    for (pid, start) in &job.procs {
        assert!(!procid::may_be_alive(*pid, *start), "{pid} was ended");
    }
    let listed = c.jobs_now();
    let now = listed.iter().find(|j| j.id == job.id).unwrap();
    assert_eq!(now.state, JobState::Exited, "{listed:?}");
    assert!(events.lock().unwrap().iter().any(|ev| matches!(
        ev,
        ish_caps::jobs::JobEvent::Ended { job_id, signal: Some(9), .. } if *job_id == job.id
    )));
}

/// A supervisor that still runs but cannot be reached (its socket was removed): a job that exits is seen to
/// exit through the recorded identities, and another is ended through them.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn jobs_of_a_supervisor_that_cannot_be_reached_follow_their_identities() {
    if !have_shell() {
        return;
    }
    let e = env();
    let c = JobController::new(e.cfg.clone());
    let mut cleanup = Cleanup::default();
    let out = c
        .run_call(req(
            &e,
            "c1",
            "mkfifo gate\nsleep 300 > /dev/null 2>&1 &\ncat gate > /dev/null 2>&1 &",
        ))
        .await
        .unwrap();
    let saved = c.persisted();
    cleanup.supervisor = Some((saved[0].supervisor_pid, saved[0].supervisor_start));
    for j in &out.jobs {
        cleanup.procs.extend(j.procs.iter().copied());
    }
    assert_eq!(out.jobs.len(), 2, "{:?}", out.jobs);
    // A job first listed before its process exec'd shows the call's command, which names both jobs; each
    // shows its own command line once it has exec'd.
    let shows = |command: &str| c.jobs_now().into_iter().find(|j| j.command == command);
    wait_until(
        "each job shows its own command",
        Duration::from_secs(10),
        || shows("sleep 300").is_some() && shows("cat gate").is_some(),
    )
    .await;
    let long = shows("sleep 300").unwrap();
    let short = shows("cat gate").unwrap();
    std::fs::remove_file(&saved[0].endpoint).unwrap();
    // The short job runs until its pipe has had a writer: it exits now, when the supervisor cannot be asked.
    drop(
        std::fs::OpenOptions::new()
            .write(true)
            .open(e.dir.path().join("gate"))
            .unwrap(),
    );
    wait_until(
        "the short job is seen to exit",
        Duration::from_secs(10),
        || {
            c.jobs_now()
                .iter()
                .any(|j| j.id == short.id && j.state == JobState::Exited)
        },
    )
    .await;
    assert!(
        c.jobs_now()
            .iter()
            .any(|j| j.id == long.id && j.state == JobState::Running),
        "{:?}",
        c.jobs_now()
    );
    let ended = c.end_job(&long.id).await.unwrap();
    assert_eq!(ended.state, JobState::Exited, "{ended:?}");
    for (pid, start) in &long.procs {
        assert!(!procid::may_be_alive(*pid, *start), "{pid} was ended");
    }
}

/// A job listed before its process exec'd shows the call's command. When its supervisor can no longer be
/// reached, the recorded identities still give its own command once it execs: in the controller that launched it,
/// and in one that takes the call over from the persisted record. A record without the shell's command line (an
/// older one) is still taken over, and its job keeps the command it was recorded with.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_job_that_execs_after_its_supervisor_cannot_be_reached_shows_its_own_command() {
    if !have_shell() {
        return;
    }
    let e = env();
    let c = JobController::new(e.cfg.clone());
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = events.clone();
    c.set_event_sink(move |ev| log.lock().unwrap().push(ev));
    let mut cleanup = Cleanup::default();
    // The job's process is a subshell that waits for the gate before it execs: until then it shows the shell's line.
    let call = "mkfifo gate\n(read line < gate; exec sleep 300) > /dev/null 2>&1 &";
    let out = c.run_call(req(&e, "c1", call)).await.unwrap();
    let saved = c.persisted();
    cleanup.supervisor = Some((saved[0].supervisor_pid, saved[0].supervisor_start));
    for j in &out.jobs {
        cleanup.procs.extend(j.procs.iter().copied());
    }
    assert_eq!(out.jobs.len(), 1, "{:?}", out.jobs);
    assert_eq!(out.jobs[0].command, call);
    std::fs::remove_file(&saved[0].endpoint).unwrap();

    let record = serde_json::to_value(&saved[0]).unwrap();
    let mut older = record.clone();
    older.as_object_mut().unwrap().remove("shell_line");
    let taken_over = JobController::new(e.cfg.clone());
    let from_older = JobController::new(e.cfg.clone());
    for (controller, record) in [(&taken_over, record), (&from_older, older)] {
        let listed = controller
            .reattach(vec![
                serde_json::from_value::<PersistedCall>(record).unwrap()
            ])
            .await;
        assert_eq!(listed[0].state, JobState::Orphaned, "{listed:?}");
        assert_eq!(listed[0].command, call);
    }

    std::fs::write(e.dir.path().join("gate"), "go\n").unwrap();
    let command = |c: &JobController| c.jobs_now()[0].command.clone();
    wait_until(
        "the job shows its own command",
        Duration::from_secs(10),
        || command(&c) == "sleep 300" && command(&taken_over) == "sleep 300",
    )
    .await;
    assert_eq!(c.jobs_now()[0].state, JobState::Running);
    assert!(events.lock().unwrap().iter().any(|ev| matches!(
        ev,
        ish_caps::jobs::JobEvent::Updated(job) if job.command == "sleep 300"
    )));
    // Once no job shows the call's command, the record no longer repeats the shell's line.
    let settled = serde_json::to_value(&c.persisted()[0]).unwrap();
    assert!(settled.get("shell_line").is_none(), "{settled}");
    // The older record's controller cannot tell the shell's line from a command: it leaves the command alone.
    from_older.refresh().await;
    assert_eq!(command(&from_older), call);
}

/// Windows: a process of a job that cannot be opened (access denied) is not taken for gone: after a restart it
/// is listed as orphaned, and ending it is `NotEnded` naming it, never a success.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_process_that_cannot_be_opened_is_never_taken_for_gone() {
    use std::os::windows::io::AsRawHandle;
    #[link(name = "advapi32")]
    extern "system" {
        fn InitializeAcl(acl: *mut u8, len: u32, revision: u32) -> i32;
        fn SetSecurityInfo(
            handle: *mut std::ffi::c_void,
            object_type: u32,
            info: u32,
            owner: *mut std::ffi::c_void,
            group: *mut std::ffi::c_void,
            dacl: *mut u8,
            sacl: *mut u8,
        ) -> u32;
    }
    // A process holding SeDebugPrivilege may open any process: this test process gives it up (it never needs it).
    {
        #[repr(C)]
        struct Privileges {
            count: u32,
            luid_low: u32,
            luid_high: i32,
            attributes: u32,
        }
        #[link(name = "advapi32")]
        extern "system" {
            fn OpenProcessToken(
                process: *mut std::ffi::c_void,
                access: u32,
                token: *mut *mut std::ffi::c_void,
            ) -> i32;
            fn LookupPrivilegeValueW(
                system: *const u16,
                name: *const u16,
                luid: *mut [u32; 2],
            ) -> i32;
            fn AdjustTokenPrivileges(
                token: *mut std::ffi::c_void,
                disable_all: i32,
                new: *const Privileges,
                len: u32,
                old: *mut Privileges,
                returned: *mut u32,
            ) -> i32;
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentProcess() -> *mut std::ffi::c_void;
            fn CloseHandle(h: *mut std::ffi::c_void) -> i32;
        }
        const TOKEN_ADJUST_PRIVILEGES: u32 = 0x20;
        const TOKEN_QUERY: u32 = 0x8;
        const SE_PRIVILEGE_REMOVED: u32 = 0x4;
        let name: Vec<u16> = "SeDebugPrivilege".encode_utf16().chain(Some(0)).collect();
        let mut luid = [0u32; 2];
        let mut token = std::ptr::null_mut();
        unsafe {
            assert_ne!(
                OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                    &mut token
                ),
                0
            );
            assert_ne!(
                LookupPrivilegeValueW(std::ptr::null(), name.as_ptr(), &mut luid),
                0
            );
            let drop_it = Privileges {
                count: 1,
                luid_low: luid[0],
                luid_high: luid[1] as i32,
                attributes: SE_PRIVILEGE_REMOVED,
            };
            AdjustTokenPrivileges(
                token,
                0,
                &drop_it,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            CloseHandle(token);
        }
    }
    struct Owned(std::process::Child);
    impl Drop for Owned {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut child = Owned(
        std::process::Command::new("ping")
            .args(["-n", "60", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let pid = child.0.id();
    let start = procid::start_time(pid).expect("the test's own process");
    // An empty, protected access list: nobody may open it any more (this test keeps its own handle).
    let mut acl = [0u64; 4];
    let acl = acl.as_mut_ptr() as *mut u8;
    assert_ne!(unsafe { InitializeAcl(acl, 32, 2) }, 0);
    const SE_KERNEL_OBJECT: u32 = 6;
    const DACL: u32 = 0x4 | 0x8000_0000;
    let set = unsafe {
        SetSecurityInfo(
            child.0.as_raw_handle() as *mut _,
            SE_KERNEL_OBJECT,
            DACL,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            acl,
            std::ptr::null_mut(),
        )
    };
    assert_eq!(set, 0, "access list set");
    assert_eq!(procid::look(pid), procid::Look::Denied);
    assert!(procid::may_be_alive(pid, start));
    let dir = tempfile::tempdir().unwrap();
    let c = JobController::new(JobsConfig::new(dir.path().join("jobs"), false));
    let job = JobInfo {
        id: "denied0000000000-1".into(),
        call_id: "c1".into(),
        run_id: None,
        owner: None,
        pid,
        pgid: None,
        command: "ping".into(),
        started_at: 1,
        state: JobState::Running,
        exit_code: None,
        signal: None,
        tracking: Tracking::JobObject,
        unattributed: false,
        log_path: None,
        procs: vec![(pid, start)],
    };
    let listed = c
        .reattach(vec![PersistedCall {
            key: "denied0000000000".into(),
            call_id: "c1".into(),
            run_id: None,
            owner: None,
            command: "ping".into(),
            endpoint: format!(r"\\.\pipe\ish-gone-{}", std::process::id()),
            supervisor_pid: 0,
            supervisor_start: 0,
            tracking: Tracking::JobObject,
            log_path: dir.path().join("c1.log"),
            jobs: vec![job.clone()],
            shell_line: None,
        }])
        .await;
    assert_eq!(listed[0].state, JobState::Orphaned, "{listed:?}");
    let error = c.end_job(&job.id).await.unwrap_err();
    assert!(
        matches!(&error, JobError::NotEnded(text) if text.contains(&pid.to_string())),
        "{error:?}"
    );
    assert!(child.0.try_wait().unwrap().is_none(), "it still runs");
}

/// After a timeout the call names the jobs of its owner that still run (its own and the owner's earlier ones),
/// never a job of another session that shares the controller.
#[tokio::test(flavor = "multi_thread")]
async fn a_timed_out_call_names_only_its_owners_running_jobs() {
    use ish_caps::jobs::with_job_owner;
    use ish_caps::shell::{ShellCallRequest, ShellLauncher};
    if !have_shell() {
        return;
    }
    let e = env();
    let c = JobController::new(e.cfg.clone());
    let mut cleanup = Cleanup::default();
    let launcher = ish_caps::jobs::SupervisorLauncher::from_controller(c.clone());
    let call = |id: &str, command: &str, timeout: u64| ShellCallRequest {
        call_id: id.into(),
        shell: ish_caps::shell::resolve_shell(),
        command: command.into(),
        cwd: e.dir.path().to_path_buf(),
        env: std::env::vars().collect(),
        timeout: Duration::from_secs(timeout),
        limits: Default::default(),
        output_path: e.dir.path().join(format!("{id}.out")),
        background_log_path: e.dir.path().join("jobs").join(format!("{id}.log")),
        confinement: None,
    };
    let server = "sleep 300 > /dev/null 2>&1 &";
    let mine = with_job_owner(
        Some("session-a".into()),
        launcher.run(call("c1", server, 20)),
    )
    .await
    .unwrap();
    let theirs = with_job_owner(
        Some("session-b".into()),
        launcher.run(call("c2", server, 20)),
    )
    .await
    .unwrap();
    for p in c.persisted() {
        cleanup.procs.push((p.supervisor_pid, p.supervisor_start));
        cleanup
            .procs
            .extend(p.jobs.iter().flat_map(|j| j.procs.clone()));
    }
    assert_eq!(mine.running_jobs.len(), 1, "{:?}", mine.running_jobs);
    assert_eq!(theirs.running_jobs.len(), 1, "{:?}", theirs.running_jobs);
    let timed_out = with_job_owner(
        Some("session-a".into()),
        launcher.run(call("c3", "sleep 30", 1)),
    )
    .await
    .unwrap();
    assert!(timed_out.timed_out);
    let named: Vec<&str> = timed_out
        .running_jobs
        .iter()
        .map(|j| j.job_id.as_str())
        .collect();
    assert_eq!(
        named,
        [mine.running_jobs[0].job_id.as_str()],
        "the owner's earlier job, and not {:?}",
        theirs.running_jobs
    );
    c.end_all().await;
}

/// Without a session the caller is the run: a timed-out call names its run's earlier jobs, never those of
/// another run that shares the controller; and a call with neither a session nor a run names only its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_timed_out_call_without_a_session_names_only_its_runs_running_jobs() {
    use ish_caps::shell::{ShellCallRequest, ShellLauncher};
    if !have_shell() {
        return;
    }
    let e = env();
    let c = JobController::new(e.cfg.clone());
    let mut cleanup = Cleanup::default();
    let launcher = |run: Option<&str>| {
        let launcher = ish_caps::jobs::SupervisorLauncher::from_controller(c.clone());
        launcher.set_run_id(run.map(String::from));
        launcher
    };
    let (run_a, run_b, no_run) = (
        launcher(Some("run-a")),
        launcher(Some("run-b")),
        launcher(None),
    );
    let call = |id: &str, command: &str, timeout: u64| ShellCallRequest {
        call_id: id.into(),
        shell: ish_caps::shell::resolve_shell(),
        command: command.into(),
        cwd: e.dir.path().to_path_buf(),
        env: std::env::vars().collect(),
        timeout: Duration::from_secs(timeout),
        limits: Default::default(),
        output_path: e.dir.path().join(format!("{id}.out")),
        background_log_path: e.dir.path().join("jobs").join(format!("{id}.log")),
        confinement: None,
    };
    let server = "sleep 300 > /dev/null 2>&1 &";
    let mine = run_a.run(call("c1", server, 20)).await.unwrap();
    let theirs = run_b.run(call("c2", server, 20)).await.unwrap();
    let nobodys = no_run.run(call("c3", server, 20)).await.unwrap();
    for p in c.persisted() {
        cleanup.procs.push((p.supervisor_pid, p.supervisor_start));
        cleanup
            .procs
            .extend(p.jobs.iter().flat_map(|j| j.procs.clone()));
    }
    let ids = |jobs: &[ish_caps::shell::ShellJob]| -> Vec<String> {
        jobs.iter().map(|j| j.job_id.clone()).collect()
    };
    for started in [&mine, &theirs, &nobodys] {
        assert_eq!(started.running_jobs.len(), 1, "{:?}", started.running_jobs);
    }
    let timed_out = run_a.run(call("c4", "sleep 30", 1)).await.unwrap();
    assert!(timed_out.timed_out);
    assert_eq!(ids(&timed_out.running_jobs), ids(&mine.running_jobs));
    let timed_out = no_run.run(call("c5", "sleep 30", 1)).await.unwrap();
    assert!(timed_out.timed_out);
    assert_eq!(ids(&timed_out.running_jobs), Vec::<String>::new());
    c.end_all().await;
}

/// What several calls left running is ended together: a close takes as long as its slowest supervisor, not as all of
/// them one after another.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn what_several_calls_left_running_is_ended_together() {
    if !have_shell() {
        return;
    }
    const CALLS: usize = 5;
    const DELAY: Duration = Duration::from_millis(1500);
    let mut e = env();
    // Each supervisor answers this late.
    e.cfg.test_hooks.supervisor_env = vec![(
        "ISH_SUPERVISOR_TEST_REPLY_DELAY_MS".into(),
        DELAY.as_millis().to_string(),
    )];
    let c = JobController::new(e.cfg.clone());
    let calls: Vec<_> = (0..CALLS)
        .map(|i| {
            let (c, request) = (c.clone(), req(&e, &format!("c{i}"), "sleep 7741 & echo up"));
            tokio::spawn(async move { c.run_call(request).await })
        })
        .collect();
    for call in calls {
        call.await.unwrap().unwrap();
    }
    let procs: Vec<(u32, u64)> = c.jobs_now().into_iter().flat_map(|j| j.procs).collect();
    assert!(procs.len() >= CALLS, "{procs:?}");
    let start = Instant::now();
    let left = c.end_unowned().await;
    let took = start.elapsed();
    assert!(left.is_empty(), "{left:?}");
    for (pid, start) in procs {
        assert_ne!(procid::start_time(pid), Some(start), "{pid} still runs");
    }
    // It asks three times: what runs, end it, what still runs. The first bound shows that the replies were late.
    // One time asked one supervisor after the other, and the two others together, would take CALLS + 2 delays.
    assert!(took >= DELAY * 2, "{took:?}");
    assert!(took < DELAY * (CALLS as u32 + 2), "{took:?}");
}
