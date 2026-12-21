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
        let signal = terminate(pid, token.as_deref());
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
fn terminate(pid: i64, token: Option<&str>) -> Option<String> {
    if !is_same_process(pid, token) {
        return None;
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
            return Some("SIGTERM".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    send(libc::SIGKILL);
    Some("SIGKILL".into())
}

#[cfg(not(unix))]
fn terminate(pid: i64, token: Option<&str>) -> Option<String> {
    if !is_same_process(pid, token) {
        return None;
    }
    let _ = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .output();
    Some("TERMINATE".into())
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn spawn_sleeper() -> std::process::Child {
        use std::os::unix::process::CommandExt;
        let mut command = std::process::Command::new("sleep");
        command.arg("60");
        command.process_group(0);
        command.spawn().unwrap()
    }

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
        assert_eq!(end.signal.as_deref(), Some("SIGTERM"));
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
}
