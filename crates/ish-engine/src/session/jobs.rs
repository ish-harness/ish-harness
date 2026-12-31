//! Background jobs as the session runtime sees them.
//!
//! The tools (`bash` and its supervisor, B.0) own the processes; they report a started job and its
//! end through [`JobNotice`]s on a [`JobHost`]. The session turns notices into
//! `background_job_started` / `background_job_ended` events, lists jobs and ends them on request,
//! ends the running ones when its session closes, and after a process death checks the recorded
//! jobs again (alive → `orphaned`, gone → `exited`).
//!
//! [`SupervisedJobs`](super::SupervisedJobs) is the host of sessions whose `bash` calls run under the job
//! supervisor; [`NoJobs`] is the host of sessions whose tools start no job.

use super::store::JobRecord;
use ish_data_plane::events::{JobInfo, UiError, UiErrorCode};
use std::time::Duration;
use tokio::sync::broadcast;

/// What a job host tells the session.
#[derive(Debug, Clone, PartialEq)]
pub enum JobNotice {
    Started {
        session_id: String,
        job: JobInfo,
        start_token: Option<String>,
        /// What the session records so a later process can take the job over ([`JobRecord::control`]).
        control: Option<serde_json::Value>,
        /// The job's processes, for a job no later process can take over ([`JobRecord::procs`]).
        procs: Vec<(u32, u64)>,
    },
    /// Processes of one of the session's calls could not be ended (`cleanup_incomplete`), outside its close.
    Warning {
        session_id: String,
        code: String,
        message: String,
        pids: Vec<u32>,
    },
    /// A running job's processes or command changed: the session records the new `control` and `procs`.
    Updated {
        session_id: String,
        job: JobInfo,
        control: Option<serde_json::Value>,
        procs: Vec<(u32, u64)>,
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

/// What ending every job of a session did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct JobsEnded {
    /// The jobs that ended, in job order.
    pub ended: Vec<JobEnd>,
    /// Processes that survived the end (after the grace period and the forced kill): the session reports
    /// them in a `warning {cleanup_incomplete, pids}` event.
    pub left: Vec<u32>,
    /// What else could not be cleaned up, such as the sandbox of the session: one `cleanup_incomplete` warning each.
    pub warnings: Vec<String>,
}

pub trait JobHost: Send + Sync {
    /// Live notices (every session; filter by `session_id`).
    fn subscribe(&self) -> broadcast::Receiver<JobNotice>;
    /// The session was started or loaded, or got other folders: `folders`, its working folder first.
    fn opened(&self, _session_id: &str, _folders: &[String]) {}
    /// Jobs of a session known to this process.
    fn list(&self, session_id: &str) -> Vec<JobInfo>;
    /// What this host knows of the jobs of a session, as the notices that say it: each job's start
    /// and, for one that ended and is still known, its end. For a session that may have missed
    /// notices. Waits for no call.
    fn now(&self, session_id: &str) -> Vec<JobNotice> {
        let started = |job: JobInfo| JobNotice::Started {
            session_id: session_id.to_string(),
            job,
            start_token: None,
            control: None,
            procs: Vec::new(),
        };
        self.list(session_id).into_iter().map(started).collect()
    }
    /// End one job (a signal to its process group), waiting for it to exit.
    fn end(&self, session_id: &str, job_id: &str) -> Result<JobEnd, UiError>;
    /// End every running job of a session (session close), and every process of a tool call of the session
    /// that has not returned. Returns what ended and the processes that survived. The close waits `within`
    /// for it: a host that asks a process to end before it kills it does both in that time.
    fn end_all(&self, session_id: &str, within: Duration) -> JobsEnded;
    /// Cancel the tool calls of a session that have not returned, as their timeout would, and wait until each
    /// has returned, so the jobs that survived them are listed (the close of a session that keeps its jobs).
    fn cancel_calls(&self, _session_id: &str) {}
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
    fn end_all(&self, _session_id: &str, _within: Duration) -> JobsEnded {
        JobsEnded::default()
    }
    fn adopt(&self, _session_id: &str, recorded: &[JobRecord]) -> Vec<JobRecord> {
        recorded.to_vec()
    }
}

pub fn job_not_found(job_id: &str) -> UiError {
    UiError::new(UiErrorCode::JobNotFound, format!("unknown job '{job_id}'"))
}
