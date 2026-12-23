//! A call whose supervisor is lost (it died, or stopped answering past the call's own timeout): its shell and
//! what the shell started are ended without it, so the command does not keep running untracked.
//!
//! Linux with a cgroup for the call: every process in it. Unix otherwise: the shell's process group, as
//! process-group control does ([`super::fallback`]), every member checked by its start time; a process that left
//! the group (`setsid`) is not found. Windows: the call's Job Object, which
//! holds every process of the call. ish opens it by name while the call runs, so it outlives the supervisor.

use super::{client, procid};
use std::time::{Duration, Instant};

/// What ends a call's processes without its supervisor.
#[cfg(unix)]
pub(super) struct Shell {
    pid: u32,
    /// The shell's start time; the supervisor's when the shell had already exited.
    start: u64,
    /// The call's cgroup, when it has one.
    #[cfg(target_os = "linux")]
    cgroup: Option<std::path::PathBuf>,
}

/// What ends a call's processes without its supervisor: a handle to the call's Job Object.
#[cfg(windows)]
pub(super) struct Shell {
    job: std::os::windows::io::OwnedHandle,
}

/// Asks the supervisor for its shell, which it starts before it answers any request.
#[cfg(unix)]
pub(super) fn shell(server: &client::Server) -> Option<Shell> {
    let reply = ask(server, "LIST")?;
    let head = reply.iter().find(|l| l.starts_with("CALL "))?;
    // The shell leads a session and a process group of its own: its pid is the group's id.
    let pid = client::kv(head)
        .get("bash_pid")
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|pid| *pid != 0)?;
    Some(Shell {
        pid,
        start: procid::start_time(pid).unwrap_or(server.start),
        #[cfg(target_os = "linux")]
        cgroup: call_cgroup(pid),
    })
}

/// The cgroup the supervisor made for the call and put its shell `pid` in.
#[cfg(target_os = "linux")]
fn call_cgroup(pid: u32) -> Option<std::path::PathBuf> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let path = text.lines().find_map(|l| l.strip_prefix("0::"))?.trim();
    let name = path.rsplit('/').next()?;
    name.starts_with("ish-call-")
        .then(|| std::path::Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/')))
}

/// Opens the call's Job Object. The supervisor makes it before it answers any request, so one answer is enough.
#[cfg(windows)]
pub(super) fn shell(server: &client::Server) -> Option<Shell> {
    use std::os::windows::io::FromRawHandle;
    ask(server, "PING")?;
    let id = server.endpoint.rsplit('\\').next()?;
    let name: Vec<u16> = job_name(id).encode_utf16().chain([0]).collect();
    let job = unsafe { win::OpenJobObjectW(win::QUERY | win::TERMINATE, 0, name.as_ptr()) };
    if job.is_null() {
        return None;
    }
    Some(Shell {
        job: unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(job) },
    })
}

/// The name of the Job Object of the call whose pipe name ends in `id` (the supervisor makes it with this name).
#[cfg(windows)]
fn job_name(id: &str) -> String {
    format!("Local\\{id}-job")
}

/// One request, asked again when it fails while the supervisor runs (an interrupted read).
fn ask(server: &client::Server, line: &str) -> Option<Vec<String>> {
    for _ in 0..3 {
        match client::request(server, line, Some(Duration::from_secs(5))) {
            Ok(reply) => return Some(reply),
            Err(_) if running(server.pid, server.start) => {}
            Err(_) => return None,
        }
    }
    None
}

/// What [`end`] ended when nothing it found is left, for the error of a call that lost its supervisor.
pub(super) fn ended(shell: &Shell) -> &'static str {
    #[cfg(target_os = "linux")]
    if shell.cgroup.is_some() {
        return "the command and everything it started were ended";
    }
    let _ = shell;
    if cfg!(windows) {
        "the command and everything it started were ended"
    } else {
        "the command's process group was ended; a process that left it (`setsid`) is not tracked and may still run"
    }
}

/// Whether the supervisor answers a request.
pub(super) fn answers(server: &client::Server) -> bool {
    ask(server, "PING").is_some()
}

/// Whether the process `(pid, start)` still runs (a zombie, ended but not yet reaped, does not).
pub(super) fn running(pid: u32, start: u64) -> bool {
    if start == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        procid::info(pid).is_some_and(|p| p.start == start && !p.zombie)
    }
    #[cfg(windows)]
    {
        procid::may_be_alive(pid, start)
    }
}

/// Stops a supervisor that still runs but no longer answers: it is the call's own.
pub(super) fn stop_supervisor(pid: u32, start: u64) {
    if start == 0 {
        return;
    }
    #[cfg(unix)]
    let _ = procid::signal_if_same(pid, start, libc::SIGKILL);
    #[cfg(windows)]
    let _ = procid::terminate_if_same(pid, start);
}

/// Ends the shell's group: `SIGTERM`, then after `grace` `SIGKILL`. Returns the processes left.
#[cfg(unix)]
pub(super) fn end(shell: &Shell, _program: &std::path::Path, grace: Duration) -> Vec<u32> {
    let members = || -> Vec<(u32, u64)> {
        let all = procid::group_members(shell.pid);
        // A leader that is not the shell is a later process that took the id and made a group of its own.
        if all
            .iter()
            .any(|p| p.pid == shell.pid && p.start != shell.start)
        {
            return Vec::new();
        }
        all.iter()
            .filter(|p| p.start >= shell.start)
            .map(|p| (p.pid, p.start))
            .collect()
    };
    let signal = |sig: i32| {
        for (pid, start) in members() {
            let _ = procid::signal_if_same(pid, start, sig);
        }
    };
    let wait = |time: Duration, sig: Option<i32>| {
        let until = Instant::now() + time;
        while !members().is_empty() && Instant::now() < until {
            // Again, so a member that joined meanwhile gets it too.
            if let Some(sig) = sig {
                signal(sig);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    signal(libc::SIGTERM);
    wait(grace, None);
    wait(Duration::from_secs(2), Some(libc::SIGKILL));
    #[cfg(target_os = "linux")]
    if let Some(cgroup) = &shell.cgroup {
        return end_cgroup(cgroup);
    }
    members().into_iter().map(|(pid, _)| pid).collect()
}

/// Kills every process in the call's cgroup (those that left the shell's group are in it too) and removes it.
/// Returns the processes left.
#[cfg(target_os = "linux")]
fn end_cgroup(cgroup: &std::path::Path) -> Vec<u32> {
    let members = || -> Vec<u32> {
        let text = std::fs::read_to_string(cgroup.join("cgroup.procs")).unwrap_or_default();
        text.lines().filter_map(|l| l.trim().parse().ok()).collect()
    };
    let until = Instant::now() + Duration::from_secs(2);
    // A process leaves the cgroup's list when it begins to exit, a moment before it is gone: every process seen
    // there is waited for.
    let mut seen: Vec<(u32, u64)> = Vec::new();
    loop {
        for pid in members() {
            if let Some(start) = procid::start_time(pid) {
                if !seen.contains(&(pid, start)) {
                    seen.push((pid, start));
                }
            }
        }
        if std::fs::write(cgroup.join("cgroup.kill"), "1").is_err() {
            // Before Linux 5.14: each member by its start time, looked at again below.
            let now = members();
            for (pid, start) in seen.iter().filter(|(pid, _)| now.contains(pid)) {
                let _ = procid::signal_if_same(*pid, *start, libc::SIGKILL);
            }
        }
        let mut left = members();
        left.extend(
            seen.iter()
                .filter(|(p, s)| running(*p, *s))
                .map(|(p, _)| *p),
        );
        left.sort_unstable();
        left.dedup();
        if left.is_empty() || Instant::now() >= until {
            let _ = std::fs::remove_dir(cgroup);
            return left;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Ends every process of the call's Job Object. Returns the processes left. The call's shell, `program`, may
/// still be starting: another one is held meanwhile ([`super::runtime_hold`]).
#[cfg(windows)]
pub(super) fn end(shell: &Shell, program: &std::path::Path, _grace: Duration) -> Vec<u32> {
    use std::os::windows::io::AsRawHandle;
    let job = shell.job.as_raw_handle();
    let _held = (!win::members(job).is_empty()).then(|| super::runtime_hold::hold(program));
    let until = Instant::now() + Duration::from_secs(2);
    super::runtime_hold::ending();
    loop {
        unsafe { win::TerminateJobObject(job, 1) };
        let left = win::members(job);
        if left.is_empty() || Instant::now() >= until {
            return left;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(windows)]
mod win {
    use std::os::windows::io::RawHandle;

    pub const QUERY: u32 = 0x0004;
    pub const TERMINATE: u32 = 0x0008;
    const BASIC_PROCESS_ID_LIST: i32 = 3;

    #[link(name = "kernel32")]
    extern "system" {
        pub fn OpenJobObjectW(access: u32, inherit: i32, name: *const u16) -> RawHandle;
        pub fn TerminateJobObject(job: RawHandle, code: u32) -> i32;
        fn QueryInformationJobObject(
            job: RawHandle,
            class: i32,
            info: *mut std::ffi::c_void,
            len: u32,
            ret: *mut u32,
        ) -> i32;
    }

    #[repr(C)]
    struct ProcessIds {
        assigned: u32,
        listed: u32,
        ids: [usize; 1024],
    }

    /// The pids of the job's processes. A list longer than the buffer is cut: the first 1024 are returned.
    pub fn members(job: RawHandle) -> Vec<u32> {
        let mut list = ProcessIds {
            assigned: 0,
            listed: 0,
            ids: [0; 1024],
        };
        unsafe {
            QueryInformationJobObject(
                job,
                BASIC_PROCESS_ID_LIST,
                (&mut list as *mut ProcessIds).cast(),
                std::mem::size_of::<ProcessIds>() as u32,
                std::ptr::null_mut(),
            );
        }
        let listed = (list.listed as usize).min(list.ids.len());
        list.ids[..listed].iter().map(|id| *id as u32).collect()
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::super::*;
    use std::ffi::c_void;
    use std::os::windows::io::RawHandle;

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenJobObjectW(access: u32, inherit: i32, name: *const u16) -> RawHandle;
        fn CloseHandle(h: RawHandle) -> i32;
        fn LocalFree(p: *mut c_void) -> *mut c_void;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn GetKernelObjectSecurity(
            h: RawHandle,
            what: u32,
            sd: *mut c_void,
            len: u32,
            need: *mut u32,
        ) -> i32;
        fn ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd: *const c_void,
            revision: u32,
            what: u32,
            text: *mut *mut u16,
            len: *mut u32,
        ) -> i32;
    }

    /// The access list of the Job Object `name`, as text.
    fn access_list(name: &str) -> String {
        const READ_CONTROL: u32 = 0x0002_0000;
        const DACL: u32 = 4;
        let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
        unsafe {
            let job = OpenJobObjectW(READ_CONTROL, 0, name.as_ptr());
            assert!(!job.is_null(), "{}", std::io::Error::last_os_error());
            let mut sd = [0u64; 512];
            let mut len = 0u32;
            let size = std::mem::size_of_val(&sd) as u32;
            let read = GetKernelObjectSecurity(job, DACL, sd.as_mut_ptr().cast(), size, &mut len);
            assert!(read != 0, "{}", std::io::Error::last_os_error());
            CloseHandle(job);
            let mut text: *mut u16 = std::ptr::null_mut();
            let ok = ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd.as_ptr().cast(),
                1,
                DACL,
                &mut text,
                std::ptr::null_mut(),
            );
            assert!(ok != 0, "{}", std::io::Error::last_os_error());
            let len = (0..).take_while(|i| *text.add(*i) != 0).count();
            let list = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
            LocalFree(text.cast());
            list
        }
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> RawHandle;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(process: RawHandle, access: u32, token: *mut RawHandle) -> i32;
        fn DuplicateTokenEx(
            token: RawHandle,
            access: u32,
            sa: *const c_void,
            level: i32,
            kind: i32,
            new: *mut RawHandle,
        ) -> i32;
        fn ConvertStringSidToSidW(text: *const u16, sid: *mut *mut c_void) -> i32;
        fn GetLengthSid(sid: *const c_void) -> u32;
        fn SetTokenInformation(token: RawHandle, class: i32, info: *const c_void, len: u32) -> i32;
        fn SetThreadToken(thread: *const RawHandle, token: RawHandle) -> i32;
        fn RevertToSelf() -> i32;
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    /// Runs `f` with this thread's token lowered to low integrity.
    fn at_low_integrity<T>(f: impl FnOnce() -> T) -> T {
        #[repr(C)]
        struct Label {
            sid: *mut c_void,
            attributes: u32,
        }
        const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
        // TOKEN_DUPLICATE | TOKEN_QUERY; SecurityImpersonation, TokenImpersonation; TokenIntegrityLevel;
        // SE_GROUP_INTEGRITY.
        unsafe {
            let (mut own, mut low) = (std::ptr::null_mut(), std::ptr::null_mut());
            let mut sid = std::ptr::null_mut();
            let ok = |r: i32| assert!(r != 0, "{}", std::io::Error::last_os_error());
            ok(OpenProcessToken(
                GetCurrentProcess(),
                0x0002 | 0x0008,
                &mut own,
            ));
            ok(DuplicateTokenEx(
                own,
                MAXIMUM_ALLOWED,
                std::ptr::null(),
                2,
                2,
                &mut low,
            ));
            ok(ConvertStringSidToSidW(
                wide("S-1-16-4096").as_ptr(),
                &mut sid,
            ));
            let label = Label {
                sid,
                attributes: 0x20,
            };
            let len = std::mem::size_of::<Label>() as u32 + GetLengthSid(sid);
            ok(SetTokenInformation(low, 25, (&raw const label).cast(), len));
            ok(SetThreadToken(std::ptr::null(), low));
            let result = f();
            ok(RevertToSelf());
            LocalFree(sid);
            CloseHandle(low);
            CloseHandle(own);
            result
        }
    }

    /// A running call: its controller and folder, its task, and the name of its Job Object.
    struct Running {
        dir: tempfile::TempDir,
        c: JobController,
        call: tokio::task::JoinHandle<Result<CallOutcome, JobError>>,
        name: Vec<u16>,
        text: String,
    }

    /// Starts `command` with the supervisor test switch `switch`; `None` without bash (never in CI).
    async fn running_call(command: &str, switch: Option<&str>) -> Option<Running> {
        let shell = crate::shell::resolve_shell();
        if !shell.is_file() {
            assert!(std::env::var_os("CI").is_none(), "bash is missing");
            return None;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = JobsConfig::new(dir.path().join("jobs"), false);
        cfg.cache_dir = Some(dir.path().join("cache"));
        if let Some(switch) = switch {
            cfg.test_hooks
                .supervisor_env
                .push((switch.into(), "1".into()));
        }
        let c = JobController::new(cfg);
        let req = CallRequest::bash("c1", command, shell, dir.path(), dir.path().join("c1.out"));
        let call = tokio::spawn({
            let c = c.clone();
            async move { c.run_call(req).await }
        });
        let end = std::time::Instant::now() + Duration::from_secs(20);
        let endpoint = loop {
            let server = c
                .inner
                .calls
                .lock()
                .values()
                .find_map(|r| r.backend.server());
            if let Some(server) = server {
                break server.endpoint;
            }
            assert!(std::time::Instant::now() < end, "no supervisor is recorded");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let text = super::job_name(endpoint.rsplit('\\').next().unwrap());
        Some(Running {
            dir,
            c,
            call,
            name: wide(&text),
            text,
        })
    }

    /// The Job Object ish opens by name grants access to its owner, the current user, and nobody else.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_calls_job_object_is_open_to_its_owner_only() {
        let Some(r) = running_call("sleep 300", None).await else {
            return;
        };
        let list = access_list(&r.text);
        r.call.abort();
        r.c.close_session().await;
        assert!(
            list.starts_with("D:P(") && list.ends_with(";;;OW)") && list.matches('(').count() == 1,
            "{list}"
        );
    }

    /// A process of the same user at low integrity (a browser's sandbox, say) cannot end the call: Windows
    /// refuses it the right to terminate the Job Object, whatever the access list says.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_low_integrity_process_cannot_terminate_a_calls_job_object() {
        let Some(r) = running_call("sleep 300", None).await else {
            return;
        };
        let open = |access: u32| unsafe {
            let job = OpenJobObjectW(access, 0, r.name.as_ptr());
            let error = std::io::Error::last_os_error();
            if job.is_null() {
                return Err(error.raw_os_error());
            }
            CloseHandle(job);
            Ok(())
        };
        let own = open(super::win::TERMINATE);
        let (end, read) =
            at_low_integrity(|| (open(super::win::TERMINATE), open(super::win::QUERY)));
        r.call.abort();
        r.c.close_session().await;
        assert_eq!(own, Ok(()));
        assert_eq!(end, Err(Some(5)), "ERROR_ACCESS_DENIED");
        // Integrity levels stop writes, not reads: the list of process ids can be read.
        assert_eq!(read, Ok(()));
    }

    /// Another object already has the name of the call's Job Object: the call gets one without a name, holds
    /// none of its processes in the other, and still ends when its caller goes away.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_whose_job_objects_name_is_taken_still_ends_on_cancel() {
        let command = "sleep 300 & cat /proc/$!/winpid > pid.tmp; mv pid.tmp pid; sleep 301";
        let switch = Some("ISH_SUPERVISOR_TEST_JOB_NAME_TAKEN");
        let Some(r) = running_call(command, switch).await else {
            return;
        };
        let end = std::time::Instant::now() + Duration::from_secs(20);
        let (pid, start) = loop {
            let text = std::fs::read_to_string(r.dir.path().join("pid")).unwrap_or_default();
            if let Ok(pid) = text.trim().parse::<u32>() {
                break (pid, procid::start_time(pid).expect("the process runs"));
            }
            assert!(std::time::Instant::now() < end, "the call never started");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let other = unsafe {
            let job = OpenJobObjectW(super::win::QUERY, 0, r.name.as_ptr());
            assert!(!job.is_null(), "{}", std::io::Error::last_os_error());
            let members = super::win::members(job);
            CloseHandle(job);
            members
        };
        r.call.abort();
        let end = std::time::Instant::now() + Duration::from_secs(10);
        while procid::start_time(pid) == Some(start) && std::time::Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let survived = procid::start_time(pid) == Some(start);
        let _ = procid::terminate_if_same(pid, start);
        r.c.close_session().await;
        assert!(other.is_empty(), "the other object holds {other:?}");
        assert!(!survived, "the cancel did not end the call");
    }
}
