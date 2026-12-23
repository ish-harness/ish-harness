//! Host control of jobs when the supervisor cannot be asked: one that cannot be reached is replaced by the
//! recorded identities, one that does not answer in time changes nothing until a job is ended through its
//! identities, and a process that cannot be looked at is never taken for gone.

#[allow(unused_imports)]
use ish_caps::jobs::{
    procid, CallRequest, JobController, JobError, JobInfo, JobState, JobsConfig, PersistedCall,
    Tracking,
};
#[cfg(unix)]
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[allow(dead_code)]
fn have_shell() -> bool {
    let s = ish_caps::shell::resolve_shell();
    s.is_file() && s.to_string_lossy().contains("bash")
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
        cfg.runtime_dir = Some(short);
    }
    Env { dir, cfg }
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
            "sleep 300 > /dev/null 2>&1 &\nsleep 2 > /dev/null 2>&1 &",
        ))
        .await
        .unwrap();
    let saved = c.persisted();
    cleanup.supervisor = Some((saved[0].supervisor_pid, saved[0].supervisor_start));
    for j in &out.jobs {
        cleanup.procs.extend(j.procs.iter().copied());
    }
    assert_eq!(out.jobs.len(), 2, "{:?}", out.jobs);
    let long = out
        .jobs
        .iter()
        .find(|j| j.command.contains("300"))
        .unwrap()
        .clone();
    let short = out
        .jobs
        .iter()
        .find(|j| j.command.contains("sleep 2"))
        .unwrap()
        .clone();
    std::fs::remove_file(&saved[0].endpoint).unwrap();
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
