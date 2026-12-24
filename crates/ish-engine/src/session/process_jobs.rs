//! A job host for tests: jobs are reported by hand ([`ProcessJobs::started`]) and ended by signalling the
//! recorded process (its group on Unix) or, on Windows, the process and its descendants. Product sessions use
//! [`SupervisedJobs`](super::SupervisedJobs) or [`NoJobs`](super::NoJobs); this host only follows the
//! recorded pid, so it is compiled for tests only.

use super::jobs::{job_not_found, JobEnd, JobHost, JobNotice, JobsEnded};
use super::store::JobRecord;
use ish_data_plane::events::{JobInfo, UiError, UiErrorCode};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;

struct Entry {
    session_id: String,
    info: JobInfo,
    start_token: Option<String>,
}

/// The default job host: jobs are reported by tools through [`ProcessJobs::started`] and
/// [`ProcessJobs::ended`]; `end` signals the process.
pub struct ProcessJobs {
    jobs: Mutex<HashMap<String, Entry>>,
    tx: broadcast::Sender<JobNotice>,
    /// Tests: an errno that every real signal fails with instead of being sent.
    #[cfg(all(test, unix))]
    fault: Mutex<Option<i32>>,
}

impl Default for ProcessJobs {
    fn default() -> Self {
        let (tx, _) = broadcast::channel(256);
        Self {
            jobs: Mutex::new(HashMap::new()),
            tx,
            #[cfg(all(test, unix))]
            fault: Mutex::new(None),
        }
    }
}

impl ProcessJobs {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// A tool started job `job` in `session_id`.
    pub fn started(&self, session_id: &str, mut job: JobInfo) {
        job.state = "running".into();
        let token = process_start_token(job.pid);
        self.jobs.lock().insert(
            job.job_id.clone(),
            Entry {
                session_id: session_id.to_string(),
                info: job.clone(),
                start_token: token.clone(),
            },
        );
        let _ = self.tx.send(JobNotice::Started {
            session_id: session_id.to_string(),
            job,
            start_token: token,
            control: None,
            procs: Vec::new(),
        });
    }

    #[cfg(all(unix, test))]
    fn terminate(
        &self,
        pid: i64,
        token: Option<&str>,
        within: Duration,
    ) -> Result<Option<String>, String> {
        let fault = *self.fault.lock();
        let (grace, kill_wait) = waits(within);
        terminate_with(
            pid,
            token,
            &TerminateOptions {
                grace,
                kill_wait,
                use_pidfd: true,
                start_token: &process_start_token,
                before_kill: &|| {},
                fault: &move |_| fault,
            },
        )
    }

    #[cfg(not(all(unix, test)))]
    fn terminate(
        &self,
        pid: i64,
        token: Option<&str>,
        within: Duration,
    ) -> Result<Option<String>, String> {
        terminate(pid, token, within)
    }

    /// End a job in `within`, if the usual waits take longer.
    fn end_within(
        &self,
        session_id: &str,
        job_id: &str,
        within: Duration,
    ) -> Result<JobEnd, UiError> {
        let entry = {
            let jobs = self.jobs.lock();
            jobs.get(job_id)
                .filter(|e| e.session_id == session_id)
                .map(|e| (e.info.pid, e.start_token.clone()))
        };
        let Some((pid, token)) = entry else {
            return Err(job_not_found(job_id));
        };
        let signal = self
            .terminate(pid, token.as_deref(), within)
            .map_err(|why| {
                UiError::new(UiErrorCode::JobNotEnded, why)
                    .with_details(serde_json::json!({"job_id": job_id}))
            })?;
        let end = JobEnd {
            job_id: job_id.to_string(),
            exit_code: signal.as_ref().and_then(|s| exit_code_for_signal(s)),
            signal,
        };
        self.ended(job_id, end.exit_code, end.signal.clone());
        Ok(end)
    }

    /// A job's process ended by itself (or was reaped).
    pub fn ended(&self, job_id: &str, exit_code: Option<i64>, signal: Option<String>) {
        let removed = self.jobs.lock().remove(job_id);
        if let Some(entry) = removed {
            let _ = self.tx.send(JobNotice::Ended {
                session_id: entry.session_id,
                job_id: job_id.to_string(),
                exit_code,
                signal,
            });
        }
    }
}

impl JobHost for ProcessJobs {
    fn subscribe(&self) -> broadcast::Receiver<JobNotice> {
        self.tx.subscribe()
    }

    fn list(&self, session_id: &str) -> Vec<JobInfo> {
        let mut jobs: Vec<JobInfo> = self
            .jobs
            .lock()
            .values()
            .filter(|e| e.session_id == session_id)
            .map(|e| e.info.clone())
            .collect();
        jobs.sort_by(|a, b| {
            a.started_at
                .cmp(&b.started_at)
                .then(a.job_id.cmp(&b.job_id))
        });
        jobs
    }

    fn now(&self, session_id: &str) -> Vec<JobNotice> {
        let jobs = self.jobs.lock();
        let own = jobs.values().filter(|e| e.session_id == session_id);
        own.map(|entry| JobNotice::Started {
            session_id: session_id.to_string(),
            job: entry.info.clone(),
            start_token: entry.start_token.clone(),
            control: None,
            procs: Vec::new(),
        })
        .collect()
    }

    fn end(&self, session_id: &str, job_id: &str) -> Result<JobEnd, UiError> {
        self.end_within(session_id, job_id, Duration::MAX)
    }

    fn end_all(&self, session_id: &str, within: Duration) -> JobsEnded {
        let listed = self.list(session_id);
        let ids: Vec<String> = listed.iter().map(|j| j.job_id.clone()).collect();
        // One thread per job: each end waits out its own grace periods, so the jobs end side by side
        // and the call takes as long as the slowest one. Results keep the job order.
        std::thread::scope(|scope| {
            let handles: Vec<_> = ids
                .iter()
                .map(|id| scope.spawn(move || self.end_within(session_id, id, within)))
                .collect();
            let mut done = JobsEnded::default();
            for (handle, job) in handles.into_iter().zip(&listed) {
                match handle
                    .join()
                    .unwrap_or_else(|p| std::panic::resume_unwind(p))
                {
                    Ok(end) => done.ended.push(end),
                    // A job whose process survived its end is reported, not dropped.
                    Err(error) if error.code == UiErrorCode::JobNotEnded => {
                        done.left.push(job.pid as u32)
                    }
                    Err(_) => {}
                }
            }
            done
        })
    }

    fn adopt(&self, session_id: &str, recorded: &[JobRecord]) -> Vec<JobRecord> {
        recorded
            .iter()
            .map(|record| {
                let mut record = record.clone();
                if record.state == "exited" {
                    return record;
                }
                // A process that exists but cannot be opened is not gone: it stays listed as orphaned, and
                // ending it reports why it could not be ended.
                let identity = process_identity(record.pid, record.start_token.as_deref());
                if identity != ProcessIdentity::Gone {
                    record.state = "orphaned".into();
                    self.jobs.lock().insert(
                        record.job_id.clone(),
                        Entry {
                            session_id: session_id.to_string(),
                            info: JobInfo {
                                job_id: record.job_id.clone(),
                                pid: record.pid,
                                command: record.command.clone(),
                                started_at: record.started_at,
                                state: "orphaned".into(),
                                exit_code: None,
                                tracking: record.tracking.clone(),
                                log_path: None,
                            },
                            start_token: record.start_token.clone(),
                        },
                    );
                } else {
                    record.state = "exited".into();
                    record.exit_code = None;
                }
                record
            })
            .collect()
    }
}

fn exit_code_for_signal(signal: &str) -> Option<i64> {
    // 128 + signal number where the platform reports a shell-style code (Linux); macOS reports none.
    if cfg!(target_os = "linux") {
        match signal {
            "SIGTERM" => Some(143),
            "SIGKILL" => Some(137),
            _ => None,
        }
    } else if cfg!(windows) {
        Some(1)
    } else {
        None
    }
}

/// The system's `ps`, where no session's command can have put or changed it.
#[cfg(all(unix, not(target_os = "linux")))]
fn ps() -> Option<std::process::Command> {
    ish_caps::own_program::system_program("ps")
        .ok()
        .map(std::process::Command::new)
}

/// The platform start time of `pid`, as an opaque token that, with the pid, identifies a process.
pub fn process_start_token(pid: i64) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let after_comm = stat.rsplit_once(')')?.1;
        // field 22 overall = 20th after the comm field
        return after_comm.split_whitespace().nth(19).map(str::to_string);
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let out = ps()?
            .args(["-o", "lstart=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return if out.status.success() && !text.is_empty() {
            Some(text)
        } else {
            None
        };
    }
    #[cfg(windows)]
    {
        return win::OpenProc::open(pid as u32, win::QUERY_LIMITED | win::SYNCHRONIZE)
            .ok()
            .filter(win::OpenProc::alive)
            .map(|p| p.created.to_string());
    }
    #[allow(unreachable_code)]
    None
}

/// What `adopt` could establish about a recorded process.
#[derive(Debug, PartialEq, Clone, Copy)]
enum ProcessIdentity {
    /// Alive, and the recorded process (or no start time was recorded).
    Same,
    /// No such process, or the pid belongs to a process created at another time.
    Gone,
    /// Exists, but could not be opened (e.g. access denied), so its identity and state are unknown.
    /// Windows only.
    #[cfg_attr(not(windows), allow(dead_code))]
    Unopenable,
}

#[cfg(windows)]
fn process_identity(pid: i64, token: Option<&str>) -> ProcessIdentity {
    if pid <= 0 || pid > u32::MAX as i64 {
        return ProcessIdentity::Gone;
    }
    match win::OpenProc::open(pid as u32, win::QUERY_LIMITED | win::SYNCHRONIZE) {
        Ok(p) if p.alive() && token.is_none_or(|t| t == p.created.to_string()) => {
            ProcessIdentity::Same
        }
        Ok(_) | Err(win::OpenError::NoSuchProcess) => ProcessIdentity::Gone,
        Err(win::OpenError::Failed(_)) => ProcessIdentity::Unopenable,
    }
}

#[cfg(not(windows))]
fn process_identity(pid: i64, token: Option<&str>) -> ProcessIdentity {
    if is_same_process(pid, token) {
        ProcessIdentity::Same
    } else {
        ProcessIdentity::Gone
    }
}

/// Whether `pid` is alive and (when a token was recorded) the same process.
#[cfg(not(windows))]
pub fn is_same_process(pid: i64, token: Option<&str>) -> bool {
    if pid <= 0 {
        return false;
    }
    let current = process_start_token(pid);
    match (current, token) {
        (None, _) => false,
        (Some(_), None) => true,
        (Some(now), Some(then)) => now == then,
    }
}

/// How long a job gets to end after SIGTERM, and how long after SIGKILL, before it is reported as not ended.
#[cfg(unix)]
const TERM_GRACE: std::time::Duration = std::time::Duration::from_secs(2);
#[cfg(unix)]
const KILL_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Both of them, when a job has `within` in all: SIGKILL comes in time also when that is short.
#[cfg(unix)]
fn waits(within: Duration) -> (Duration, Duration) {
    let grace = TERM_GRACE.min(within / 2);
    (grace, KILL_WAIT.min(within - grace))
}

/// What `terminate` consults and may be told to do differently (tests): the timings, whether to use pidfds
/// (Linux), where the start time comes from, a hook that runs between SIGTERM and SIGKILL, and a fault
/// hook: given a real signal (never 0) it may answer an errno, and then that signal is not sent and fails
/// with that errno (always `None` outside tests).
#[cfg(unix)]
struct TerminateOptions<'a> {
    grace: std::time::Duration,
    kill_wait: std::time::Duration,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    use_pidfd: bool,
    start_token: &'a dyn Fn(i64) -> Option<String>,
    before_kill: &'a dyn Fn(),
    fault: &'a dyn Fn(i32) -> Option<i32>,
}

/// End a job: SIGTERM to its process group (or to the process when it leads no group), SIGKILL after a
/// grace period. Returns the signal that ended it (`None` when it was already gone, or is no longer the
/// recorded process). Reports success only once the process (and its group) has really ended; a signal
/// that is refused or a process that outlives SIGKILL is an error and the job stays listed.
///
/// Identity (B.0): on Linux a pidfd is opened first and the start time read through the same pid, so every
/// signal to the leader goes to the process that was checked. Members of its group are found by scanning
/// for the group id and held through pidfds; they are not tied to the start time. That is sound because a
/// group id is not given to another process while the group has members, and the scan stops at once when
/// the pid belongs to a different process. Where there are no pidfds (macOS, Linux before 5.3) or they
/// carry no signals (a seccomp filter that denies `pidfd_send_signal`) the start time is read again right
/// before each signal; the window between that check and the signal remains and is documented in the plan.
#[cfg(unix)]
#[cfg_attr(test, allow(dead_code))]
fn terminate(pid: i64, token: Option<&str>, within: Duration) -> Result<Option<String>, String> {
    let (grace, kill_wait) = waits(within);
    terminate_with(
        pid,
        token,
        &TerminateOptions {
            grace,
            kill_wait,
            use_pidfd: true,
            start_token: &process_start_token,
            before_kill: &|| {},
            fault: &|_| None,
        },
    )
}

#[cfg(unix)]
fn terminate_with(
    pid: i64,
    token: Option<&str>,
    options: &TerminateOptions<'_>,
) -> Result<Option<String>, String> {
    if pid <= 0 || pid > i32::MAX as i64 {
        return Ok(None);
    }
    #[cfg(target_os = "linux")]
    if options.use_pidfd {
        if let Some(result) = pidfd::terminate(pid as i32, token, options) {
            return result;
        }
    }
    terminate_checking_start_time(pid as i32, token, options)
}

/// A negative pid to `kill` means a process group, and `-1` means every process the caller may signal:
/// only pids above 1 may be used as a group.
#[cfg(unix)]
fn may_signal_group(pid: i32) -> bool {
    pid > 1
}

#[cfg(unix)]
fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

#[cfg(unix)]
fn refused(pid: i32, error: i32) -> String {
    format!(
        "could not signal process {pid}: {}",
        std::io::Error::from_raw_os_error(error)
    )
}

#[cfg(unix)]
#[derive(PartialEq, Clone, Copy)]
enum Leader {
    /// The recorded process.
    Same,
    /// No process with the pid; members of its group may remain (the pid stays taken while they do).
    Gone,
    /// Another process has the pid: the recorded one, and with it its group, has ended.
    Other,
}

#[cfg(unix)]
fn leader_state(pid: i32, token: Option<&str>, options: &TerminateOptions<'_>) -> Leader {
    match ((options.start_token)(pid as i64), token) {
        (None, _) => Leader::Gone,
        (Some(_), None) => Leader::Same,
        (Some(now), Some(then)) if now == then => Leader::Same,
        _ => Leader::Other,
    }
}

#[cfg(unix)]
enum Sent {
    Delivered,
    /// Nothing is left to signal (or the pid is another process now): the job has ended.
    Nothing,
}

/// `kill(2)`, unless the fault hook injects a failure for this signal.
#[cfg(unix)]
fn kill_or_fault(target: i32, sig: i32, options: &TerminateOptions<'_>) -> Result<(), i32> {
    if let Some(error) = (options.fault)(sig) {
        return Err(error);
    }
    if unsafe { libc::kill(target, sig) } == 0 {
        Ok(())
    } else {
        Err(errno())
    }
}

/// Signal the group and the process after checking, right now, that the pid is still the recorded process.
#[cfg(unix)]
fn send_checked(
    pid: i32,
    sig: i32,
    token: Option<&str>,
    options: &TerminateOptions<'_>,
) -> Result<Sent, String> {
    let state = leader_state(pid, token, options);
    if state == Leader::Other {
        return Ok(Sent::Nothing);
    }
    let mut delivered = false;
    let mut denied = None;
    if may_signal_group(pid) {
        match kill_or_fault(-pid, sig, options) {
            Ok(()) => delivered = true,
            Err(libc::EPERM) => denied = Some(libc::EPERM),
            Err(_) => {}
        }
    }
    if !delivered && state == Leader::Same {
        // Not a group leader (or not a signalable group): signal the process itself.
        match kill_or_fault(pid, sig, options) {
            Ok(()) => delivered = true,
            Err(libc::ESRCH) => {}
            Err(other) => denied = Some(other),
        }
    }
    match (delivered, denied) {
        (true, _) => Ok(Sent::Delivered),
        (false, Some(error)) => Err(refused(pid, error)),
        (false, None) => Ok(Sent::Nothing),
    }
}

/// Whether the recorded process, or members of its group, are still running (zombies are not).
#[cfg(unix)]
fn running(pid: i32, token: Option<&str>, options: &TerminateOptions<'_>) -> bool {
    match leader_state(pid, token, options) {
        Leader::Other => false,
        Leader::Same if is_alive_not_zombie(pid as i64) => true,
        _ => may_signal_group(pid) && group_has_running_members(pid),
    }
}

#[cfg(all(unix, target_os = "linux"))]
fn group_has_running_members(pgid: i32) -> bool {
    pidfd::group_members(pgid).iter().any(|_| true)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn group_has_running_members(pgid: i32) -> bool {
    let out = ps().map(|mut ps| ps.args(["-A", "-o", "pgid=", "-o", "stat="]).output());
    let Some(Ok(out)) = out else {
        return false;
    };
    String::from_utf8_lossy(&out.stdout).lines().any(|line| {
        let mut fields = line.split_whitespace();
        fields.next().and_then(|g| g.parse::<i32>().ok()) == Some(pgid)
            && fields.next().is_some_and(|stat| !stat.starts_with('Z'))
    })
}

#[cfg(unix)]
fn wait_until_ended(limit: std::time::Duration, alive: impl Fn() -> bool) -> bool {
    let deadline = std::time::Instant::now() + limit;
    loop {
        if !alive() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[cfg(unix)]
fn terminate_checking_start_time(
    pid: i32,
    token: Option<&str>,
    options: &TerminateOptions<'_>,
) -> Result<Option<String>, String> {
    if matches!(
        send_checked(pid, libc::SIGTERM, token, options)?,
        Sent::Nothing
    ) {
        return Ok(None);
    }
    if wait_until_ended(options.grace, || running(pid, token, options)) {
        return Ok(Some("SIGTERM".into()));
    }
    (options.before_kill)();
    // The start time is read again before every signal: a pid that was reused during the grace period is
    // not signalled. SIGKILL is repeated until nothing is left, so a member forked after one round is
    // caught by the next.
    let deadline = std::time::Instant::now() + options.kill_wait;
    let mut killed = false;
    loop {
        match send_checked(pid, libc::SIGKILL, token, options)? {
            Sent::Nothing => return Ok(Some(if killed { "SIGKILL" } else { "SIGTERM" }.into())),
            Sent::Delivered => killed = true,
        }
        if !running(pid, token, options) {
            return Ok(Some("SIGKILL".into()));
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!("process {pid} is still running after SIGKILL"));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Linux: identity through pidfds (`pidfd_open`, `pidfd_send_signal`; the same raw calls as the
/// supervisor, which are kernel 5.3 and later).
#[cfg(target_os = "linux")]
mod pidfd {
    use super::{errno, may_signal_group, refused, wait_until_ended, TerminateOptions};

    pub struct Pidfd {
        pub pid: i32,
        fd: i32,
    }

    impl Drop for Pidfd {
        fn drop(&mut self) {
            unsafe { libc::close(self.fd) };
        }
    }

    impl Pidfd {
        pub fn open(pid: i32) -> Result<Pidfd, i32> {
            let fd = unsafe {
                libc::syscall(libc::SYS_pidfd_open, pid as libc::c_long, 0 as libc::c_long)
            };
            if fd < 0 {
                Err(errno())
            } else {
                Ok(Pidfd { pid, fd: fd as i32 })
            }
        }

        /// Whether the process still exists. A process this user may not signal exists too: only
        /// `ESRCH` means it is gone.
        pub fn exists(&self) -> bool {
            self.send(0) != Err(libc::ESRCH)
        }

        pub fn send(&self, sig: i32) -> Result<(), i32> {
            let r = unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    self.fd as libc::c_long,
                    sig as libc::c_long,
                    0 as libc::c_long,
                    0 as libc::c_long,
                )
            };
            if r == 0 {
                Ok(())
            } else {
                Err(errno())
            }
        }
    }

    pub struct Stat {
        pub state: char,
        pub pgrp: i32,
        pub start: String,
    }

    pub fn stat(pid: i32) -> Option<Stat> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = text.rsplit_once(')')?.1;
        let mut fields = rest.split_whitespace();
        let state = fields.next()?.chars().next()?;
        let pgrp = fields.nth(1)?.parse().ok()?;
        // field 22 overall = 20th after the comm field; state and pgrp used up 3 of them.
        let start = fields.nth(16)?.to_string();
        Some(Stat { state, pgrp, start })
    }

    /// The processes of group `pgid` that are running, each held through a pidfd opened and then
    /// re-checked (still in the group, not a zombie, still alive). While a group has members its id cannot
    /// be given to another process, so these are the members of the group the job started.
    pub fn group_members(pgid: i32) -> Vec<Pidfd> {
        let mut found = Vec::new();
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return found;
        };
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<i32>().ok())
            else {
                continue;
            };
            if !stat(pid).is_some_and(|s| s.pgrp == pgid && s.state != 'Z') {
                continue;
            }
            let Ok(fd) = Pidfd::open(pid) else { continue };
            if stat(pid).is_some_and(|s| s.pgrp == pgid && s.state != 'Z') && fd.exists() {
                found.push(fd);
            }
        }
        found
    }

    enum Targets {
        /// What to signal now (empty: nothing is running any more, or the pid is another process).
        Found(Vec<Pidfd>),
        /// pidfds are not available here.
        Unsupported,
    }

    fn targets(pid: i32, token: Option<&str>) -> Targets {
        let mut found = Vec::new();
        match Pidfd::open(pid) {
            Ok(leader) => {
                // A leader reaped between the open and the read is treated like one that is gone: its
                // group may still have members.
                if let Some(now) = stat(pid) {
                    if token.is_some_and(|t| t != now.start) {
                        // Another process has the pid, so the recorded one and its group have ended.
                        return Targets::Found(found);
                    }
                    if now.state != 'Z' && leader.exists() {
                        if now.pgrp != pid {
                            // Leads no group: only the process itself is ours to signal.
                            return Targets::Found(vec![leader]);
                        }
                        found.push(leader);
                    }
                }
            }
            Err(libc::ESRCH) => {}
            Err(_) => return Targets::Unsupported,
        }
        if may_signal_group(pid) {
            found.extend(group_members(pid).into_iter().filter(|m| m.pid != pid));
        }
        Targets::Found(found)
    }

    fn signal_all(
        targets: &[Pidfd],
        sig: i32,
        options: &TerminateOptions<'_>,
    ) -> Result<(), String> {
        for target in targets {
            let sent = match (options.fault)(sig) {
                Some(error) => Err(error),
                None => target.send(sig),
            };
            match sent {
                Ok(()) | Err(libc::ESRCH) => {}
                Err(error) => return Err(refused(target.pid, error)),
            }
        }
        Ok(())
    }

    /// Whether this process may send signals through pidfds at all: a container's seccomp filter can allow
    /// `pidfd_open` and deny `pidfd_send_signal`.
    fn usable() -> bool {
        // SAFETY: getpid has no preconditions.
        Pidfd::open(unsafe { libc::getpid() }).is_ok_and(|own| own.send(0).is_ok())
    }

    /// `None` when pidfds are not available or signals through them are refused (the caller checks the start
    /// time instead).
    pub fn terminate(
        pid: i32,
        token: Option<&str>,
        options: &TerminateOptions<'_>,
    ) -> Option<Result<Option<String>, String>> {
        if !usable() {
            return None;
        }
        let first = match targets(pid, token) {
            Targets::Unsupported => return None,
            Targets::Found(found) => found,
        };
        Some((|| {
            if first.is_empty() {
                return Ok(None);
            }
            signal_all(&first, libc::SIGTERM, options)?;
            drop(first);
            let running = || matches!(targets(pid, token), Targets::Found(f) if !f.is_empty());
            if wait_until_ended(options.grace, running) {
                return Ok(Some("SIGTERM".into()));
            }
            (options.before_kill)();
            // Each round looks at the group again, so a member forked after the previous snapshot is
            // killed by the next round.
            let deadline = std::time::Instant::now() + options.kill_wait;
            let mut killed = false;
            loop {
                match targets(pid, token) {
                    Targets::Found(found) if found.is_empty() => {
                        return Ok(Some(if killed { "SIGKILL" } else { "SIGTERM" }.into()))
                    }
                    Targets::Found(found) => {
                        if std::time::Instant::now() >= deadline {
                            return Err(format!("process {pid} is still running after SIGKILL"));
                        }
                        signal_all(&found, libc::SIGKILL, options)?;
                        killed = true;
                    }
                    Targets::Unsupported => return Ok(Some("SIGKILL".into())),
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        })())
    }
}

/// Windows: end the process and its descendants (found by parent id, each created no earlier than its
/// parent, so a reused pid is never matched), every one through a handle opened and checked before
/// anything is terminated (`TerminateProcess(…, 1)`). Returns `"TERMINATE"` once the process has ended,
/// `None` when it was already gone or is no longer the recorded process, and an error when it could not
/// be ended (including a process that Windows does not let this user open: it is not "gone").
#[cfg(windows)]
fn terminate(pid: i64, token: Option<&str>, within: Duration) -> Result<Option<String>, String> {
    let begun = std::time::Instant::now();
    let wait = || Duration::from_secs(5).min(within.saturating_sub(begun.elapsed()));
    if pid <= 0 || pid > u32::MAX as i64 {
        return Ok(None);
    }
    let root = match win::OpenProc::open(
        pid as u32,
        win::QUERY_LIMITED | win::SYNCHRONIZE | win::TERMINATE,
    ) {
        Ok(root) => root,
        Err(win::OpenError::NoSuchProcess) => return Ok(None),
        Err(win::OpenError::Failed(code)) => {
            return Err(format!(
                "could not open process {pid} to end it (Windows error {code})"
            ))
        }
    };
    let same = token.is_none_or(|t| t == root.created.to_string());
    if !(same && root.alive()) {
        return Ok(None);
    }
    let (descendants, unreachable) = win::descendants(&root);
    for child in descendants.iter().rev() {
        child.terminate();
    }
    // TerminateProcess returns before the process is gone: wait until each one has ended.
    for child in &descendants {
        child.wait_exit(wait());
    }
    let refused = (!root.terminate()).then(win::last_error);
    ended_after_terminate(pid, refused, root.wait_exit(wait()))?;
    if let Some((child, code)) = unreachable.first() {
        return Err(format!(
            "process {pid} ended, but its descendant {child} could not be opened to end it (Windows error {code})"
        ));
    }
    Ok(Some("TERMINATE".into()))
}

/// Whether a process is known to have ended after `TerminateProcess` on its handle. Windows refuses to terminate
/// a process that is already ending (access denied, error 5: it was just terminated, or exits because its
/// children were), and such a process is still running for a moment: a refusal (`refused`, the Windows error)
/// is an error only when the process has not ended once its handle has had the time to signal
/// (`ended_in_time`).
#[cfg(any(windows, test))]
fn ended_after_terminate(
    pid: i64,
    refused: Option<u32>,
    ended_in_time: bool,
) -> Result<(), String> {
    match (ended_in_time, refused) {
        (true, _) => Ok(()),
        (false, Some(code)) => Err(format!(
            "could not end process {pid} (Windows error {code})"
        )),
        (false, None) => Err(format!("process {pid} did not end after TerminateProcess")),
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::time::Duration;

    type Handle = *mut c_void;
    pub const TERMINATE: u32 = 0x0001;
    pub const QUERY_LIMITED: u32 = 0x1000;
    pub const SYNCHRONIZE: u32 = 0x0010_0000;
    const WAIT_OBJECT_0: u32 = 0;
    const TH32CS_SNAPPROCESS: u32 = 0x2;

    #[repr(C)]
    struct FileTime {
        lo: u32,
        hi: u32,
    }
    #[repr(C)]
    struct ProcessEntry32W {
        size: u32,
        usage: u32,
        pid: u32,
        heap: usize,
        module: u32,
        threads: u32,
        ppid: u32,
        pri_class: i32,
        flags: u32,
        exe: [u16; 260],
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn CloseHandle(h: Handle) -> i32;
        fn GetProcessTimes(
            h: Handle,
            c: *mut FileTime,
            e: *mut FileTime,
            k: *mut FileTime,
            u: *mut FileTime,
        ) -> i32;
        fn TerminateProcess(h: Handle, code: u32) -> i32;
        fn GetExitCodeProcess(h: Handle, code: *mut u32) -> i32;
        fn WaitForSingleObject(h: Handle, ms: u32) -> u32;
        fn GetLastError() -> u32;
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> Handle;
        fn Process32FirstW(snapshot: Handle, entry: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(snapshot: Handle, entry: *mut ProcessEntry32W) -> i32;
    }

    const ERROR_INVALID_PARAMETER: u32 = 87;

    /// Why a process could not be opened.
    #[derive(Debug, PartialEq)]
    pub enum OpenError {
        /// There is no process with that id (`OpenProcess` reports `ERROR_INVALID_PARAMETER`).
        NoSuchProcess,
        /// The process exists or may exist but could not be opened, e.g. access denied (5).
        Failed(u32),
    }

    pub fn last_error() -> u32 {
        unsafe { GetLastError() }
    }

    /// A process handle with the creation time read through it.
    pub struct OpenProc {
        handle: Handle,
        pub pid: u32,
        pub created: u64,
    }

    impl Drop for OpenProc {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.handle) };
        }
    }

    impl OpenProc {
        pub fn open(pid: u32, access: u32) -> Result<OpenProc, OpenError> {
            let handle = unsafe { OpenProcess(access, 0, pid) };
            if handle.is_null() {
                return Err(match unsafe { GetLastError() } {
                    ERROR_INVALID_PARAMETER => OpenError::NoSuchProcess,
                    code => OpenError::Failed(code),
                });
            }
            let (mut c, mut e, mut k, mut u) = (
                FileTime { lo: 0, hi: 0 },
                FileTime { lo: 0, hi: 0 },
                FileTime { lo: 0, hi: 0 },
                FileTime { lo: 0, hi: 0 },
            );
            if unsafe { GetProcessTimes(handle, &mut c, &mut e, &mut k, &mut u) } == 0 {
                let code = unsafe { GetLastError() };
                unsafe { CloseHandle(handle) };
                return Err(OpenError::Failed(code));
            }
            Ok(OpenProc {
                handle,
                pid,
                created: ((c.hi as u64) << 32) | c.lo as u64,
            })
        }

        /// Not yet exited (the handle needs `SYNCHRONIZE`).
        pub fn alive(&self) -> bool {
            unsafe { WaitForSingleObject(self.handle, 0) != WAIT_OBJECT_0 }
        }

        /// Not yet exited, judged by the exit code (needs only `QUERY_LIMITED`).
        pub fn still_active(&self) -> bool {
            const STILL_ACTIVE: u32 = 259;
            let mut code = 0u32;
            unsafe { GetExitCodeProcess(self.handle, &mut code) == 0 || code == STILL_ACTIVE }
        }

        pub fn terminate(&self) -> bool {
            unsafe { TerminateProcess(self.handle, 1) != 0 }
        }

        pub fn wait_exit(&self, limit: Duration) -> bool {
            let ms = limit.as_millis().min(u32::MAX as u128 - 1) as u32;
            unsafe { WaitForSingleObject(self.handle, ms) == WAIT_OBJECT_0 }
        }
    }

    /// Every (pid, parent pid) in a snapshot of the running processes.
    fn parent_pairs() -> Vec<(u32, u32)> {
        let mut pairs = Vec::new();
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snapshot.is_null() || snapshot as isize == -1 {
                return pairs;
            }
            let mut entry: ProcessEntry32W = std::mem::zeroed();
            entry.size = std::mem::size_of::<ProcessEntry32W>() as u32;
            let mut more = Process32FirstW(snapshot, &mut entry) != 0;
            while more {
                pairs.push((entry.pid, entry.ppid));
                more = Process32NextW(snapshot, &mut entry) != 0;
            }
            CloseHandle(snapshot);
        }
        pairs
    }

    /// Handles to the live descendants of `root`, parents before children, and the (pid, Windows error) of
    /// children that exist but could not be opened. A process counts as a child only when it was created
    /// no earlier than its parent, so a parent id left over from a process that has since exited never
    /// matches.
    pub fn descendants(root: &OpenProc) -> (Vec<OpenProc>, Vec<(u32, u32)>) {
        let pairs = parent_pairs();
        let mut found: Vec<OpenProc> = Vec::new();
        let mut unreachable: Vec<(u32, u32)> = Vec::new();
        let mut next = 0usize;
        // (pid, created) of the parent whose children are looked for next; the root first.
        let mut queue: Vec<(u32, u64)> = vec![(root.pid, root.created)];
        while next < queue.len() {
            let (parent, parent_created) = queue[next];
            next += 1;
            for &(pid, ppid) in &pairs {
                if ppid != parent || pid == parent || pid == root.pid {
                    continue;
                }
                if found.iter().any(|f| f.pid == pid) {
                    continue;
                }
                let child = match OpenProc::open(pid, QUERY_LIMITED | SYNCHRONIZE | TERMINATE) {
                    Ok(child) => child,
                    Err(OpenError::NoSuchProcess) => continue,
                    Err(OpenError::Failed(code)) => {
                        // Not openable for ending it. Read only its creation time to tell a real child
                        // from a stale parent id (a process created before the parent is no child).
                        match OpenProc::open(pid, QUERY_LIMITED) {
                            Ok(info) => {
                                if info.created >= parent_created && info.still_active() {
                                    unreachable.push((pid, code));
                                }
                            }
                            Err(OpenError::NoSuchProcess) => {}
                            // Not even that can be read: whether it is a child cannot be told, so it
                            // is reported as one that could not be ended (the conservative answer).
                            Err(OpenError::Failed(_)) => unreachable.push((pid, code)),
                        }
                        continue;
                    }
                };
                if child.created >= parent_created && child.alive() {
                    queue.push((pid, child.created));
                    found.push(child);
                }
            }
        }
        (found, unreachable)
    }
}

#[cfg(unix)]
fn is_alive_not_zombie(pid: i64) -> bool {
    if unsafe { libc::kill(pid as i32, 0) } != 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            if let Some(state) = stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.trim().chars().next())
            {
                return state != 'Z';
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        // A zombie still answers kill(0); `ps` reports its state.
        let out = ps().map(|mut ps| ps.args(["-o", "stat=", "-p", &pid.to_string()]).output());
        if let Some(Ok(out)) = out {
            let text = String::from_utf8_lossy(&out.stdout);
            return !text.trim().is_empty() && !text.trim().starts_with('Z');
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn spawn_sleeper() -> std::process::Child {
        use std::os::unix::process::CommandExt;
        let mut command = std::process::Command::new("sleep");
        command.arg("60");
        command.process_group(0);
        command.spawn().unwrap()
    }

    #[cfg(windows)]
    fn spawn_sleeper() -> std::process::Child {
        std::process::Command::new("ping")
            .args(["-n", "60", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap()
    }

    #[cfg(unix)]
    const ENDED_BY: &str = "SIGTERM";
    #[cfg(windows)]
    const ENDED_BY: &str = "TERMINATE";

    fn info(job_id: &str, pid: i64) -> JobInfo {
        JobInfo {
            job_id: job_id.into(),
            pid,
            command: "sleep 60".into(),
            started_at: 1,
            state: "running".into(),
            exit_code: None,
            tracking: Some("process_group".into()),
            log_path: None,
        }
    }

    #[test]
    fn end_signals_the_process_and_unknown_job_is_an_error() {
        let host = ProcessJobs::new();
        let mut child = spawn_sleeper();
        host.started("s", info("j1", child.id() as i64));
        assert_eq!(host.list("s").len(), 1);
        assert!(host.list("other").is_empty());
        let reaper = std::thread::spawn(move || child.wait());
        let end = host.end("s", "j1").unwrap();
        assert_eq!(end.signal.as_deref(), Some(ENDED_BY));
        reaper.join().unwrap().unwrap();
        assert!(host.list("s").is_empty());
        assert_eq!(
            host.end("s", "nope").unwrap_err().code,
            UiErrorCode::JobNotFound
        );
    }

    #[test]
    fn adopt_marks_alive_orphaned_and_gone_exited() {
        let host = ProcessJobs::new();
        let mut child = spawn_sleeper();
        let pid = child.id() as i64;
        let token = process_start_token(pid);
        let alive = JobRecord {
            job_id: "a".into(),
            pid,
            command: "sleep".into(),
            started_at: 1,
            start_token: token.clone(),
            state: "running".into(),
            exit_code: None,
            signal: None,
            tracking: None,
            control: None,
            procs: Vec::new(),
            log_path: None,
        };
        let reused = JobRecord {
            job_id: "b".into(),
            start_token: Some("some-other-start".into()),
            ..alive.clone()
        };
        let adopted = host.adopt("s", &[alive, reused]);
        assert_eq!(adopted[0].state, "orphaned");
        assert_eq!(adopted[1].state, "exited");
        assert_eq!(host.list("s").len(), 1);
        let end = host.end("s", "a").unwrap();
        assert!(end.signal.is_some());
        let _ = child.wait();
    }

    /// A group leader that ignores SIGTERM (so SIGKILL is needed); returns once it has said it is ready.
    #[cfg(unix)]
    fn spawn_term_ignorer() -> std::process::Child {
        use std::io::BufRead;
        use std::os::unix::process::CommandExt;
        let mut command = std::process::Command::new("sh");
        command
            .args(["-c", "trap '' TERM; echo ready; while :; do sleep 1; done"])
            .stdout(std::process::Stdio::piped());
        command.process_group(0);
        let mut child = command.spawn().unwrap();
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line.trim(), "ready");
        child
    }

    #[cfg(unix)]
    fn options<'a>(
        use_pidfd: bool,
        start_token: &'a dyn Fn(i64) -> Option<String>,
        before_kill: &'a dyn Fn(),
    ) -> TerminateOptions<'a> {
        TerminateOptions {
            grace: std::time::Duration::from_millis(300),
            kill_wait: std::time::Duration::from_secs(5),
            use_pidfd,
            start_token,
            before_kill,
            fault: &|_| None,
        }
    }

    /// Both ways of keeping identity: pidfds (Linux) and the start time read again before each signal.
    #[cfg(unix)]
    fn identity_modes() -> Vec<bool> {
        if cfg!(target_os = "linux") {
            vec![true, false]
        } else {
            vec![false]
        }
    }

    #[cfg(unix)]
    fn still_running(pid: i64) -> bool {
        is_alive_not_zombie(pid)
    }

    #[cfg(unix)]
    #[test]
    fn a_process_that_ignores_sigterm_is_killed_and_reported_as_sigkill() {
        for use_pidfd in identity_modes() {
            let mut child = spawn_term_ignorer();
            let pid = child.id() as i64;
            let token = process_start_token(pid);
            let reaper = std::thread::spawn(move || child.wait());
            let ended = terminate_with(
                pid,
                token.as_deref(),
                &options(use_pidfd, &process_start_token, &|| {}),
            );
            assert_eq!(ended, Ok(Some("SIGKILL".into())), "pidfd={use_pidfd}");
            reaper.join().unwrap().unwrap();
        }
    }

    /// Denies `pidfd_send_signal` to the calling thread, as a container's seccomp filter can.
    #[cfg(target_os = "linux")]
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

    #[cfg(target_os = "linux")]
    #[test]
    fn a_job_is_ended_where_signals_through_pidfds_are_denied() {
        let ended = std::thread::spawn(|| {
            let mut child = spawn_term_ignorer();
            deny_pidfd_signals();
            let pid = child.id() as i64;
            let token = process_start_token(pid);
            let ended = terminate_with(
                pid,
                token.as_deref(),
                &options(true, &process_start_token, &|| {}),
            );
            unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
            child.wait().unwrap();
            ended
        });
        assert_eq!(ended.join().unwrap(), Ok(Some("SIGKILL".into())));
    }

    #[cfg(unix)]
    #[test]
    fn the_start_time_is_read_again_before_sigkill() {
        // After SIGTERM and before SIGKILL the pid changes hands (modelled by a different start time):
        // the new owner must not be killed. Without the second check the process below dies.
        let mut child = spawn_term_ignorer();
        let pid = child.id() as i64;
        let token = process_start_token(pid);
        let reused = std::cell::Cell::new(false);
        let start_token = |p: i64| {
            if reused.get() {
                Some("another process".to_string())
            } else {
                process_start_token(p)
            }
        };
        let ended = terminate_with(
            pid,
            token.as_deref(),
            &options(false, &start_token, &|| reused.set(true)),
        );
        let alive = still_running(pid);
        child.kill().unwrap(); // ours: started above
        child.wait().unwrap();
        assert_eq!(ended, Ok(Some("SIGTERM".into())));
        assert!(alive, "the process that now owns the pid was killed");
    }

    #[cfg(unix)]
    #[test]
    fn members_of_the_group_are_ended_after_the_leader_has_exited() {
        use std::io::Write;
        use std::os::unix::process::CommandExt;
        for use_pidfd in identity_modes() {
            let mut command = std::process::Command::new("sh");
            command
                .args(["-c", "sleep 60 & read x"])
                .stdin(std::process::Stdio::piped());
            command.process_group(0);
            let mut leader = command.spawn().unwrap();
            let pid = leader.id() as i64;
            let token = process_start_token(pid);
            assert!(token.is_some());
            // The member exists once the leader has started it; end the leader and reap it.
            let started = std::time::Instant::now();
            while !group_has_running_members_of(pid as i32, 2) {
                assert!(started.elapsed().as_secs() < 10, "the member never started");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            writeln!(leader.stdin.take().unwrap()).unwrap();
            leader.wait().unwrap();
            assert!(process_start_token(pid).is_none(), "the leader is gone");
            assert!(group_has_running_members(pid as i32));
            let ended = terminate_with(
                pid,
                token.as_deref(),
                &options(use_pidfd, &process_start_token, &|| {}),
            );
            assert!(
                ended.as_ref().is_ok_and(Option::is_some),
                "{ended:?} pidfd={use_pidfd}"
            );
            assert!(
                !group_has_running_members(pid as i32),
                "the group outlived its leader (pidfd={use_pidfd})"
            );
        }
    }

    /// At least `n` running processes (the shell and `sleep`) in group `pgid` or the member alone.
    #[cfg(unix)]
    fn group_has_running_members_of(pgid: i32, n: usize) -> bool {
        let out = std::process::Command::new("ps")
            .args(["-A", "-o", "pgid=", "-o", "stat="])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|line| {
                let mut f = line.split_whitespace();
                f.next().and_then(|g| g.parse::<i32>().ok()) == Some(pgid)
                    && f.next().is_some_and(|stat| !stat.starts_with('Z'))
            })
            .count()
            >= n
    }

    /// Jobs of a session end side by side: two that ignore SIGTERM take one grace period, not two.
    #[cfg(unix)]
    #[test]
    fn end_all_ends_the_jobs_concurrently() {
        let host = ProcessJobs::new();
        let mut children: Vec<_> = (0..2).map(|_| spawn_term_ignorer()).collect();
        for (n, child) in children.iter().enumerate() {
            host.started("s", info(&format!("j{n}"), child.id() as i64));
        }
        let reapers: Vec<_> = children
            .drain(..)
            .map(|mut c| std::thread::spawn(move || c.wait()))
            .collect();
        let started = std::time::Instant::now();
        let ended = host.end_all("s", Duration::MAX).ended;
        let took = started.elapsed();
        for reaper in reapers {
            reaper.join().unwrap().unwrap();
        }
        assert_eq!(ended.len(), 2);
        assert_eq!(ended[0].job_id, "j0");
        assert!(ended.iter().all(|e| e.signal.as_deref() == Some("SIGKILL")));
        assert!(
            took < TERM_GRACE * 2 - std::time::Duration::from_millis(200),
            "jobs were ended one after another: {took:?}"
        );
    }

    /// A member that joins the group after SIGKILL was first sent is killed by a later round.
    #[cfg(unix)]
    #[test]
    fn a_member_forked_after_the_first_sigkill_is_killed_too() {
        use std::os::unix::process::CommandExt;
        struct Cleanup(Vec<std::process::Child>);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                for child in &mut self.0 {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        for use_pidfd in identity_modes() {
            let mut leader = spawn_term_ignorer();
            let pid = leader.id() as i64;
            let token = process_start_token(pid);
            let late = std::sync::Mutex::new(Cleanup(Vec::new()));
            let sent = std::cell::Cell::new(false);
            // On the first SIGKILL a new member joins the group. With pidfds the signal is then sent to
            // the members found before it; without them the group signal is made to fail, so only the
            // leader is signalled this round and the newcomer is left for the next one.
            let join_the_group = |sig: i32| {
                if sig != libc::SIGKILL || sent.replace(true) {
                    return None;
                }
                let mut command = std::process::Command::new("sleep");
                command.arg("60").process_group(pid as i32);
                late.lock().unwrap().0.push(command.spawn().unwrap());
                if use_pidfd {
                    None
                } else {
                    Some(libc::ESRCH)
                }
            };
            let ended = terminate_with(
                pid,
                token.as_deref(),
                &TerminateOptions {
                    kill_wait: std::time::Duration::from_secs(2),
                    fault: &join_the_group,
                    ..options(use_pidfd, &process_start_token, &|| {})
                },
            );
            let newcomer = late.lock().unwrap().0.first().map(|c| c.id() as i64);
            let survived = newcomer.is_some_and(still_running);
            let _ = leader.kill();
            let _ = leader.wait();
            drop(late);
            assert_eq!(ended, Ok(Some("SIGKILL".into())), "pidfd={use_pidfd}");
            assert!(!survived, "pidfd={use_pidfd}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_signal_is_an_error_and_the_job_stays_listed() {
        // The refusal is injected: nothing is signalled to a process this test does not own, and the
        // result does not depend on the user running the tests (root included).
        for use_pidfd in identity_modes() {
            let mut child = spawn_sleeper();
            let pid = child.id() as i64;
            let token = process_start_token(pid);
            let denied = |_sig: i32| Some(libc::EPERM);
            let ended = terminate_with(
                pid,
                token.as_deref(),
                &TerminateOptions {
                    fault: &denied,
                    ..options(use_pidfd, &process_start_token, &|| {})
                },
            );
            let error = ended.expect_err("a refused signal is not a success");
            assert!(
                error.contains(&format!("could not signal process {pid}")),
                "{error}"
            );
            assert!(still_running(pid), "nothing was sent");
            child.kill().unwrap(); // ours
            child.wait().unwrap();
        }
        let host = ProcessJobs::new();
        let mut child = spawn_sleeper();
        let pid = child.id() as i64;
        host.started("s", info("j1", pid));
        *host.fault.lock() = Some(libc::EPERM);
        let error = host.end("s", "j1").unwrap_err();
        assert_eq!(error.code, UiErrorCode::JobNotEnded);
        assert_eq!(error.details, serde_json::json!({"job_id": "j1"}));
        assert_eq!(host.list("s").len(), 1, "the job is still listed");
        assert!(still_running(pid), "nothing was sent");
        // Once the signal is no longer refused the same job ends.
        *host.fault.lock() = None;
        let reaper = std::thread::spawn(move || child.wait());
        assert!(host.end("s", "j1").unwrap().signal.is_some());
        reaper.join().unwrap().unwrap();
        assert!(host.list("s").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn pid_1_and_below_are_never_signalled_as_a_group() {
        // kill(-1, …) would signal every process the user may signal.
        assert!(!may_signal_group(1));
        assert!(!may_signal_group(0));
        assert!(!may_signal_group(-1));
        assert!(may_signal_group(2));
    }

    #[cfg(windows)]
    #[test]
    fn an_access_denied_process_is_an_error_and_a_missing_one_is_gone() {
        // The System process (pid 4) cannot be opened for termination by a user. Checked first, so that
        // nothing is terminated if this ever were allowed.
        let denied = win::OpenProc::open(4, win::QUERY_LIMITED | win::SYNCHRONIZE | win::TERMINATE);
        assert!(
            matches!(denied, Err(win::OpenError::Failed(5))),
            "expected access denied for pid 4"
        );
        drop(denied);
        let host = ProcessJobs::new();
        host.started("s", info("denied", 4));
        let error = host.end("s", "denied").unwrap_err();
        assert_eq!(error.code, UiErrorCode::JobNotEnded);
        assert_eq!(host.list("s").len(), 1, "the job is still listed");

        let missing = 0x7FFF_FFF0u32;
        assert_eq!(
            win::OpenProc::open(missing, win::QUERY_LIMITED).err(),
            Some(win::OpenError::NoSuchProcess)
        );
        host.started("s", info("gone", missing as i64));
        assert_eq!(host.end("s", "gone").unwrap().signal, None);
        assert_eq!(host.list("s").len(), 1, "only the denied job is left");
    }

    /// A refused `TerminateProcess` is an error only for a process that then does not end: one that was already
    /// ending is refused and has ended.
    #[test]
    fn a_refused_terminate_of_a_process_that_ends_is_not_an_error() {
        assert_eq!(ended_after_terminate(7, None, true), Ok(()));
        assert_eq!(ended_after_terminate(7, Some(5), true), Ok(()));
        assert_eq!(
            ended_after_terminate(7, Some(5), false),
            Err("could not end process 7 (Windows error 5)".into())
        );
        assert_eq!(
            ended_after_terminate(7, None, false),
            Err("process 7 did not end after TerminateProcess".into())
        );
    }

    /// Ending a process that is being terminated at that moment (Windows refuses the second `TerminateProcess`
    /// while the process is still there) succeeds: it has ended.
    #[cfg(windows)]
    #[test]
    fn ending_a_process_that_is_already_ending_succeeds() {
        for _ in 0..20 {
            let mut child = spawn_sleeper();
            let pid = child.id() as i64;
            let token = process_start_token(pid);
            child.kill().unwrap();
            let ended = terminate(pid, token.as_deref(), std::time::Duration::from_secs(5));
            assert!(ended.is_ok(), "{ended:?}");
            child.wait().unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn end_ends_the_descendants_and_reports_the_termination_code() {
        // cmd waits for its child, so ping is cmd's descendant.
        let mut shell = std::process::Command::new("cmd")
            .args(["/C", "ping -n 60 127.0.0.1 >NUL"])
            .spawn()
            .unwrap();
        let pid = shell.id();
        let root = win::OpenProc::open(pid, win::QUERY_LIMITED | win::SYNCHRONIZE).unwrap();
        let mut children = Vec::new();
        for _ in 0..100 {
            children = win::descendants(&root).0.iter().map(|c| c.pid).collect();
            if !children.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        drop(root);
        assert!(!children.is_empty(), "cmd started no child");
        let host = ProcessJobs::new();
        host.started("s", info("j1", pid as i64));
        let end = host.end("s", "j1").unwrap();
        assert_eq!(end.signal.as_deref(), Some("TERMINATE"));
        assert_eq!(end.exit_code, Some(1));
        assert_eq!(shell.wait().unwrap().code(), Some(1));
        for child in children {
            assert!(
                process_start_token(child as i64).is_none(),
                "descendant {child} outlived the job"
            );
        }
    }
}
