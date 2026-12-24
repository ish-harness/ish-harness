//! The session job host backed by the job supervisor (B.0): sessions list, end and, after a restart, take over
//! the background jobs their turns' `bash` calls started under per-call supervisors.
//!
//! A turn runs under [`ish_caps::jobs::with_job_owner`] with its session id, so each job the turn starts carries
//! its session as `owner`. The host follows the [`JobController`]s it is given ([`SupervisedJobs::attach`]):
//! their `Started`, `Updated` and `Ended` events become [`JobNotice`]s, and each notice carries the job's
//! [`PersistedCall`] (its call's supervisor endpoint, pid and start time, and every process of the job by pid
//! and start time), which the session keeps in its job record. After the process hosting the session died,
//! [`adopt`](JobHost::adopt) hands those records to a controller ([`JobController::reattach`]): when the
//! supervisor still answers, listing and `end_job` go through it; when it is gone, each recorded process is
//! checked by its start time and only a process that still is the recorded one is ever signalled.

use super::jobs::{job_not_found, JobEnd, JobHost, JobNotice, JobsEnded};
use super::store::JobRecord;
use ish_caps::jobs::{
    JobController, JobEvent, JobInfo as CapsJob, JobState, JobsConfig, PersistedCall, Tracking,
};
use ish_data_plane::events::{JobInfo, UiError, UiErrorCode};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::broadcast;

/// The job host of sessions whose `bash` calls run under the job supervisor.
pub struct SupervisedJobs {
    shared: Arc<Shared>,
}

struct Shared {
    controllers: Mutex<Vec<JobController>>,
    tx: broadcast::Sender<JobNotice>,
    /// Jobs taken over from an earlier process: listed as `orphaned` while they run (a job started in this
    /// process stays `running`, also after its session was closed and loaded again here).
    adopted: Mutex<HashSet<String>>,
}

/// The runtime the host's synchronous calls drive the controllers' asynchronous work on (never dropped, so it
/// is never shut down inside another runtime).
fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("ish-session-jobs")
            .enable_all()
            .build()
            .expect("session jobs runtime")
    })
}

/// Runs `future` to its end from synchronous code, inside or outside a runtime.
pub(super) fn block<T: Send>(future: impl std::future::Future<Output = T> + Send) -> T {
    std::thread::scope(|scope| {
        scope
            .spawn(|| runtime().block_on(future))
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

/// The error of an `end` the controller refused: an unknown job is `job_not_found`, any other failure is
/// `job_not_ended` (the job stays listed).
pub(super) fn end_error(job_id: &str, error: ish_caps::jobs::JobError) -> UiError {
    match error {
        ish_caps::jobs::JobError::NotFound(_) => job_not_found(job_id),
        other => UiError::new(UiErrorCode::JobNotEnded, other.to_string())
            .with_details(serde_json::json!({"job_id": job_id})),
    }
}

/// Where the host's own controller (for jobs taken over after a restart) keeps background logs: in ish's
/// per-user temp folder.
fn own_jobs_dir() -> std::path::PathBuf {
    ish_caps::user_temp_dir("session-jobs")
}

/// The processes a job no later process can take over (no `control`) is recorded with: each by pid and start
/// time, as the controller knows them.
fn group_only_procs(control: &Option<serde_json::Value>, job: &CapsJob) -> Vec<(u32, u64)> {
    if control.is_some() {
        return Vec::new();
    }
    job.procs.clone()
}

fn tracking_name(tracking: Tracking) -> &'static str {
    match tracking {
        Tracking::Subreaper => "subreaper",
        Tracking::Session => "session",
        Tracking::JobObject => "job_object",
        Tracking::ProcessGroup => "process_group",
    }
}

pub(super) fn signal_name(signal: Option<i32>) -> Option<String> {
    signal.map(ish_caps::jobs::signal_name)
}

impl Default for SupervisedJobs {
    fn default() -> Self {
        let (tx, _) = broadcast::channel(256);
        Self {
            shared: Arc::new(Shared {
                controllers: Mutex::new(Vec::new()),
                tx,
                adopted: Mutex::new(HashSet::new()),
            }),
        }
    }
}

impl SupervisedJobs {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Follow `controller`: the jobs its calls start under a session's owner become that session's jobs. A
    /// controller already followed is not added twice.
    pub fn attach(&self, controller: &JobController) {
        {
            let mut controllers = self.shared.controllers.lock();
            if controllers.iter().any(|c| c.same(controller)) {
                return;
            }
            controllers.push(controller.clone());
        }
        let weak_shared = Arc::downgrade(&self.shared);
        let weak_controller = controller.downgrade();
        controller.add_event_sink(move |event| {
            let (Some(shared), Some(controller)) =
                (weak_shared.upgrade(), weak_controller.upgrade())
            else {
                // This host is gone: the sink is removed.
                return false;
            };
            shared.forward(&controller, event);
            true
        });
    }

    /// Tells the sessions `notice`.
    pub(super) fn tell(&self, notice: JobNotice) {
        let _ = self.shared.tx.send(notice);
    }

    /// The controllers this host follows (the first takes over jobs after a restart).
    pub fn controllers(&self) -> Vec<JobController> {
        self.shared.controllers.lock().clone()
    }

    /// The controller a restarted session's jobs are taken over by: the first one followed, else one of the
    /// host's own (which only ever controls taken-over jobs).
    fn home(&self) -> JobController {
        if let Some(first) = self.shared.controllers.lock().first() {
            return first.clone();
        }
        let own = JobController::new(JobsConfig::new(own_jobs_dir(), false));
        self.attach(&own);
        own
    }

    /// Waits for every `bash` call of a session whose turn was cancelled to finish, so the jobs that survived
    /// it are listed.
    fn settle_abandoned(&self, session_id: &str) {
        let unsettled: Vec<JobController> = self
            .shared
            .controllers
            .lock()
            .iter()
            .filter(|c| c.has_abandoned_calls(Some(session_id)))
            .cloned()
            .collect();
        for controller in unsettled {
            block(async { controller.settle_abandoned(Some(session_id)).await });
        }
    }

    /// The running job `job_id` of `session_id` and the controller that has it (an ended job is not found, as
    /// with the other hosts).
    fn find(&self, session_id: &str, job_id: &str) -> Option<(JobController, CapsJob)> {
        self.shared.controllers.lock().iter().find_map(|c| {
            c.jobs_now()
                .into_iter()
                .find(|j| {
                    j.id == job_id
                        && j.owner.as_deref() == Some(session_id)
                        && j.state != JobState::Exited
                })
                .map(|j| (c.clone(), j))
        })
    }
}

impl Shared {
    fn info(&self, job: &CapsJob) -> JobInfo {
        let state = match job.state {
            JobState::Exited => "exited",
            JobState::Orphaned => "orphaned",
            _ if self.adopted.lock().contains(&job.id) => "orphaned",
            _ => "running",
        };
        JobInfo {
            job_id: job.id.clone(),
            pid: job.pid as i64,
            command: job.command.clone(),
            started_at: job.started_at as i64,
            state: state.into(),
            exit_code: job.exit_code.map(i64::from),
            tracking: Some(tracking_name(job.tracking).into()),
            log_path: job.log_path.as_ref().map(|p| p.display().to_string()),
        }
    }

    /// The notice of the start of `job`, for its session.
    fn started(&self, controller: &JobController, job: &CapsJob) -> Option<JobNotice> {
        let control = controller.persisted_job(&job.id);
        let control = control.and_then(|p| serde_json::to_value(p).ok());
        let procs = group_only_procs(&control, job);
        Some(JobNotice::Started {
            session_id: job.owner.clone()?,
            job: self.info(job),
            start_token: None,
            control,
            procs,
        })
    }

    fn forward(&self, controller: &JobController, event: JobEvent) {
        let control = |id: &str| {
            controller
                .persisted_job(id)
                .and_then(|p| serde_json::to_value(p).ok())
        };
        let notice = match event {
            JobEvent::Started(job) => {
                let Some(started) = self.started(controller, &job) else {
                    return;
                };
                started
            }
            JobEvent::Updated(job) => {
                let Some(session_id) = job.owner.clone() else {
                    return;
                };
                let control = control(&job.id);
                let procs = group_only_procs(&control, &job);
                JobNotice::Updated {
                    session_id,
                    job: self.info(&job),
                    control,
                    procs,
                }
            }
            JobEvent::Ended {
                job_id,
                owner,
                exit_code,
                signal,
            } => {
                // The event names the owner: the job's call may already be forgotten.
                let Some(session_id) = owner else { return };
                self.adopted.lock().remove(&job_id);
                JobNotice::Ended {
                    session_id,
                    job_id,
                    exit_code: exit_code.map(i64::from),
                    signal: signal_name(signal),
                }
            }
            JobEvent::Warning {
                code,
                message,
                pids,
                owner,
            } => {
                let Some(session_id) = owner else { return };
                JobNotice::Warning {
                    session_id,
                    code,
                    message,
                    pids,
                }
            }
        };
        let _ = self.tx.send(notice);
    }
}

impl JobHost for SupervisedJobs {
    fn subscribe(&self) -> broadcast::Receiver<JobNotice> {
        self.shared.tx.subscribe()
    }

    fn list(&self, session_id: &str) -> Vec<JobInfo> {
        self.settle_abandoned(session_id);
        let mut jobs: Vec<JobInfo> = self
            .shared
            .controllers
            .lock()
            .iter()
            .flat_map(|c| c.jobs_now())
            .filter(|j| j.owner.as_deref() == Some(session_id) && j.state != JobState::Exited)
            .map(|j| self.shared.info(&j))
            .collect();
        jobs.sort_by(|a, b| {
            a.started_at
                .cmp(&b.started_at)
                .then(a.job_id.cmp(&b.job_id))
        });
        jobs
    }

    fn now(&self, session_id: &str) -> Vec<JobNotice> {
        let mut now = Vec::new();
        for controller in self.controllers() {
            for job in controller.jobs_now() {
                if job.owner.as_deref() != Some(session_id) {
                    continue;
                }
                now.extend(self.shared.started(&controller, &job));
                if job.state == JobState::Exited {
                    now.push(JobNotice::Ended {
                        session_id: session_id.to_string(),
                        job_id: job.id,
                        exit_code: job.exit_code.map(i64::from),
                        signal: signal_name(job.signal),
                    });
                }
            }
        }
        now
    }

    fn end(&self, session_id: &str, job_id: &str) -> Result<JobEnd, UiError> {
        self.settle_abandoned(session_id);
        let Some((controller, _)) = self.find(session_id, job_id) else {
            return Err(job_not_found(job_id));
        };
        let ended = block(async { controller.end_job(job_id).await })
            .map_err(|error| end_error(job_id, error))?;
        self.shared.adopted.lock().remove(job_id);
        Ok(JobEnd {
            job_id: job_id.to_string(),
            exit_code: ended.exit_code.map(i64::from),
            signal: signal_name(ended.signal),
        })
    }

    fn end_all(&self, session_id: &str, _within: Duration) -> JobsEnded {
        let mut done = JobsEnded::default();
        let running = |job: &CapsJob| {
            job.owner.as_deref() == Some(session_id) && job.state != JobState::Exited
        };
        let ended_before: HashSet<String> = (self.controllers().iter())
            .flat_map(|c| c.jobs_now())
            .filter(|job| !running(job))
            .map(|job| job.id)
            .collect();
        // Each is told at once, also while a cancelled call still returns: the supervisor that was told ends and
        // kills the processes by itself, whether ish still waits for it, or runs, or not.
        // Every process of every call of the session ends through its supervisor's end-all, a call that has not
        // returned (its turn was just cancelled, or it still runs) and a process not listed as a job included. The
        // jobs of an isolated sandbox outlive the session: only its calls that have not returned are ended.
        let controllers = self.controllers();
        let left = block(futures::future::join_all(controllers.iter().map(
            |controller| async move {
                if controller.isolated() {
                    controller.cancel_calls(Some(session_id)).await;
                    return Vec::new();
                }
                controller.end_owned(session_id).await
            },
        )));
        done.left.extend(left.into_iter().flatten());
        let mut ended: Vec<CapsJob> = (controllers.iter())
            .flat_map(|c| c.jobs_now())
            .filter(|job| job.owner.as_deref() == Some(session_id) && !running(job))
            .filter(|job| !ended_before.contains(&job.id))
            .collect();
        ended.sort_by(|a, b| (a.started_at, &a.id).cmp(&(b.started_at, &b.id)));
        for job in ended {
            self.shared.adopted.lock().remove(&job.id);
            done.ended.push(JobEnd {
                exit_code: job.exit_code.map(i64::from),
                signal: signal_name(job.signal),
                job_id: job.id,
            });
        }
        done.left.sort_unstable();
        done.left.dedup();
        done
    }

    fn cancel_calls(&self, session_id: &str) {
        for controller in self.controllers() {
            block(async { controller.cancel_calls(Some(session_id)).await });
        }
    }

    fn adopt(&self, session_id: &str, recorded: &[JobRecord]) -> Vec<JobRecord> {
        // This session's jobs that a controller of this process already controls: none is taken over again, and
        // one started here (not taken over from an earlier process) is still the session's running job.
        let here: HashMap<String, CapsJob> = (self.shared.controllers.lock().iter())
            .flat_map(|c| c.jobs_now())
            .filter(|j| j.owner.as_deref() == Some(session_id) && j.state != JobState::Exited)
            .map(|j| (j.id.clone(), j))
            .collect();
        let calls: Vec<PersistedCall> = recorded
            .iter()
            .filter(|r| r.state != "exited" && !here.contains_key(&r.job_id))
            .filter_map(|r| {
                let mut call: PersistedCall = serde_json::from_value(r.control.clone()?).ok()?;
                // Only the recorded job, as this session's.
                call.jobs.retain(|j| j.id == r.job_id);
                call.owner = Some(session_id.to_string());
                for job in call.jobs.iter_mut() {
                    job.owner = Some(session_id.to_string());
                }
                Some(call)
            })
            .collect();
        let mut taken: HashMap<String, CapsJob> = if calls.is_empty() {
            HashMap::new()
        } else {
            let home = self.home();
            block(async { home.reattach(calls).await })
                .into_iter()
                .filter(|j| j.owner.as_deref() == Some(session_id))
                .map(|j| (j.id.clone(), j))
                .collect()
        };
        let started_here = |job: &CapsJob| {
            job.state == JobState::Running
                && here.contains_key(&job.id)
                && !self.shared.adopted.lock().contains(&job.id)
        };
        taken.extend(here.clone());
        recorded
            .iter()
            .map(|record| {
                let mut record = record.clone();
                if record.state == "exited" {
                    return record;
                }
                match taken.get(&record.job_id) {
                    Some(job) if started_here(job) => {
                        record.state = "running".into();
                        record.command = job.command.clone();
                    }
                    Some(job) if job.state != JobState::Exited => {
                        self.shared.adopted.lock().insert(job.id.clone());
                        record.state = "orphaned".into();
                        record.command = job.command.clone();
                    }
                    // A job under process-group control has no supervisor record: no later process can take it
                    // over (it is not listed, and ending it is `job_not_found`), but its recorded processes are
                    // checked: while any of them still runs (its first may have exited) it is `orphaned`, not
                    // ended.
                    None if record.control.is_none()
                        && record.procs.iter().any(|&(pid, start)| {
                            ish_caps::jobs::procid::may_be_alive(pid, start)
                        }) =>
                    {
                        record.state = "orphaned".into();
                    }
                    // Ended while ish was away, as its supervisor tells: with the code it gave.
                    Some(job) => {
                        record.state = "exited".into();
                        record.exit_code = job.exit_code.map(i64::from);
                        record.signal = signal_name(job.signal);
                    }
                    // Gone.
                    _ => {
                        record.state = "exited".into();
                        record.exit_code = None;
                    }
                }
                record
            })
            .collect()
    }
}

#[cfg(test)]
#[path = "supervised_jobs_tests.rs"]
mod tests;
