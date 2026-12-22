//! Background jobs as the session runtime sees them.
//!
//! The tools (`bash` and its supervisor, B.0) own the processes; they report a started job and its
//! end through [`JobNotice`]s on a [`JobHost`]. The session turns notices into
//! `background_job_started` / `background_job_ended` events, lists jobs and ends them on request,
//! ends the running ones when its session closes, and after a process death checks the recorded
//! jobs by pid and start token (alive → `orphaned`, gone → `exited`).
//!
//! [`ProcessJobs`] is the default host: an in-process table that signals a job's process group
//! (Unix) or process. A host with its own registry (the supervisor) implements [`JobHost`].

use super::store::JobRecord;
use ish_data_plane::events::{JobInfo, UiError, UiErrorCode};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::broadcast;

/// What a job host tells the session.
#[derive(Debug, Clone, PartialEq)]
pub enum JobNotice {
    Started {
        session_id: String,
        job: JobInfo,
        start_token: Option<String>,
    },
    Ended {
        session_id: String,
        job_id: String,
        exit_code: Option<i64>,
        signal: Option<String>,
    },
}

/// How a job ended.
#[derive(Debug, Clone, PartialEq)]
pub struct JobEnd {
    pub job_id: String,
    pub exit_code: Option<i64>,
    pub signal: Option<String>,
}

pub trait JobHost: Send + Sync {
    /// Live notices (every session; filter by `session_id`).
    fn subscribe(&self) -> broadcast::Receiver<JobNotice>;
    /// Jobs of a session known to this process.
    fn list(&self, session_id: &str) -> Vec<JobInfo>;
    /// End one job (a signal to its process group), waiting for it to exit.
    fn end(&self, session_id: &str, job_id: &str) -> Result<JobEnd, UiError>;
    /// End every running job of a session (session close). Returns what ended.
    fn end_all(&self, session_id: &str) -> Vec<JobEnd>;
    /// Take over jobs recorded before a restart: alive → `orphaned`, gone → `exited`.
    /// Returns the jobs with their checked state.
    fn adopt(&self, session_id: &str, recorded: &[JobRecord]) -> Vec<JobRecord>;
}

/// A host without jobs (SDK agents whose tools start none).
#[derive(Default)]
pub struct NoJobs;

impl JobHost for NoJobs {
    fn subscribe(&self) -> broadcast::Receiver<JobNotice> {
        broadcast::channel(1).1
    }
    fn list(&self, _session_id: &str) -> Vec<JobInfo> {
        Vec::new()
    }
    fn end(&self, _session_id: &str, job_id: &str) -> Result<JobEnd, UiError> {
        Err(job_not_found(job_id))
    }
    fn end_all(&self, _session_id: &str) -> Vec<JobEnd> {
        Vec::new()
    }
    fn adopt(&self, _session_id: &str, recorded: &[JobRecord]) -> Vec<JobRecord> {
        recorded.to_vec()
    }
}

pub fn job_not_found(job_id: &str) -> UiError {
    UiError::new(UiErrorCode::JobNotFound, format!("unknown job '{job_id}'"))
}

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
}

impl Default for ProcessJobs {
    fn default() -> Self {
        let (tx, _) = broadcast::channel(256);
        Self {
            jobs: Mutex::new(HashMap::new()),
            tx,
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
        });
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

    fn end(&self, session_id: &str, job_id: &str) -> Result<JobEnd, UiError> {
        let entry = {
            let jobs = self.jobs.lock();
            jobs.get(job_id)
                .filter(|e| e.session_id == session_id)
                .map(|e| (e.info.pid, e.start_token.clone()))
        };
        let Some((pid, token)) = entry else {
            return Err(job_not_found(job_id));
        };
        let signal = terminate(pid, token.as_deref())
            .map_err(|why| UiError::new(UiErrorCode::InvalidRequest, why))?;
        let end = JobEnd {
            job_id: job_id.to_string(),
            exit_code: signal.as_ref().and_then(|s| exit_code_for_signal(s)),
            signal,
        };
        self.ended(job_id, end.exit_code, end.signal.clone());
        Ok(end)
    }

    fn end_all(&self, session_id: &str) -> Vec<JobEnd> {
        let ids: Vec<String> = self
            .list(session_id)
            .into_iter()
            .map(|j| j.job_id)
            .collect();
        ids.iter()
            .filter_map(|id| self.end(session_id, id).ok())
            .collect()
    }

    fn adopt(&self, session_id: &str, recorded: &[JobRecord]) -> Vec<JobRecord> {
        recorded
            .iter()
            .map(|record| {
                let mut record = record.clone();
                if record.state == "exited" {
                    return record;
                }
                if is_same_process(record.pid, record.start_token.as_deref()) {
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
        let out = std::process::Command::new("ps")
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
            .filter(win::OpenProc::alive)
            .map(|p| p.created.to_string());
    }
    #[allow(unreachable_code)]
    None
}

/// Whether `pid` is alive and (when a token was recorded) the same process.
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

/// Signal the process group (falling back to the process) with SIGTERM, then SIGKILL after a grace
/// period. Returns the signal that ended it (`None` when it was already gone).
#[cfg(unix)]
fn terminate(pid: i64, token: Option<&str>) -> Result<Option<String>, String> {
    if !is_same_process(pid, token) {
        return Ok(None);
    }
    let send = |sig: i32| unsafe {
        // A job is a process group leader when started by the supervisor; otherwise signal the pid.
        let group = libc::kill(-(pid as i32), sig);
        if group != 0 {
            libc::kill(pid as i32, sig);
        }
    };
    send(libc::SIGTERM);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        if !is_alive_not_zombie(pid) {
            return Ok(Some("SIGTERM".into()));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    send(libc::SIGKILL);
    Ok(Some("SIGKILL".into()))
}

/// Windows: end the process and its descendants (found by parent id, each created no earlier than its
/// parent, so a reused pid is never matched), every one through a handle opened and checked before
/// anything is terminated (`TerminateProcess(…, 1)`). Returns `"TERMINATE"` once the process has ended,
/// `None` when it was already gone or is no longer the recorded process, and an error when it could not
/// be ended.
#[cfg(windows)]
fn terminate(pid: i64, token: Option<&str>) -> Result<Option<String>, String> {
    if pid <= 0 {
        return Ok(None);
    }
    let Some(root) = win::OpenProc::open(
        pid as u32,
        win::QUERY_LIMITED | win::SYNCHRONIZE | win::TERMINATE,
    ) else {
        return Ok(None);
    };
    let same = token.is_none_or(|t| t == root.created.to_string());
    if !(same && root.alive()) {
        return Ok(None);
    }
    let descendants = win::descendants(&root);
    for child in descendants.iter().rev() {
        child.terminate();
    }
    // TerminateProcess returns before the process is gone: wait until each one has ended.
    for child in &descendants {
        child.wait_exit(std::time::Duration::from_secs(5));
    }
    if !root.terminate() && root.alive() {
        return Err(format!(
            "could not end process {pid} (Windows error {})",
            win::last_error()
        ));
    }
    if !root.wait_exit(std::time::Duration::from_secs(5)) {
        return Err(format!("process {pid} did not end after TerminateProcess"));
    }
    Ok(Some("TERMINATE".into()))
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
        fn WaitForSingleObject(h: Handle, ms: u32) -> u32;
        fn GetLastError() -> u32;
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> Handle;
        fn Process32FirstW(snapshot: Handle, entry: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(snapshot: Handle, entry: *mut ProcessEntry32W) -> i32;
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
        pub fn open(pid: u32, access: u32) -> Option<OpenProc> {
            let handle = unsafe { OpenProcess(access, 0, pid) };
            if handle.is_null() {
                return None;
            }
            let (mut c, mut e, mut k, mut u) = (
                FileTime { lo: 0, hi: 0 },
                FileTime { lo: 0, hi: 0 },
                FileTime { lo: 0, hi: 0 },
                FileTime { lo: 0, hi: 0 },
            );
            if unsafe { GetProcessTimes(handle, &mut c, &mut e, &mut k, &mut u) } == 0 {
                unsafe { CloseHandle(handle) };
                return None;
            }
            Some(OpenProc {
                handle,
                pid,
                created: ((c.hi as u64) << 32) | c.lo as u64,
            })
        }

        /// Not yet exited (the handle needs `SYNCHRONIZE`).
        pub fn alive(&self) -> bool {
            unsafe { WaitForSingleObject(self.handle, 0) != WAIT_OBJECT_0 }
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

    /// Handles to the live descendants of `root`, parents before children. A process counts as a child
    /// only when it was created no earlier than its parent, so a parent id left over from a process that
    /// has since exited never matches.
    pub fn descendants(root: &OpenProc) -> Vec<OpenProc> {
        let pairs = parent_pairs();
        let mut found: Vec<OpenProc> = Vec::new();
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
                let Some(child) = OpenProc::open(pid, QUERY_LIMITED | SYNCHRONIZE | TERMINATE)
                else {
                    continue;
                };
                if child.created >= parent_created && child.alive() {
                    queue.push((pid, child.created));
                    found.push(child);
                }
            }
        }
        found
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
        if let Ok(out) = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
        {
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
            tracking: None,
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
            children = win::descendants(&root).iter().map(|c| c.pid).collect();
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
