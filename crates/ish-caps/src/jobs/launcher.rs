//! [`ShellLauncher`] backed by the job supervisor (the `bash` tool's launch side).

use super::*;
use crate::shell::{ShellCallOutcome, ShellCallRequest, ShellJob, ShellLauncher};
use async_trait::async_trait;

/// Runs `bash` calls under per-call supervisors. Hold the [`JobController`] (from [`controller`](Self::controller))
/// for `jobs()`, `end_job`, events and session close.
#[derive(Clone)]
pub struct SupervisorLauncher {
    controller: JobController,
    run_id: Arc<parking_lot::Mutex<Option<String>>>,
}

impl std::fmt::Debug for SupervisorLauncher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SupervisorLauncher")
            .field("isolated", &self.controller.isolated())
            .finish()
    }
}

impl SupervisorLauncher {
    pub fn new(cfg: JobsConfig) -> Self {
        SupervisorLauncher {
            controller: JobController::new(cfg),
            run_id: Default::default(),
        }
    }

    pub fn from_controller(controller: JobController) -> Self {
        SupervisorLauncher {
            controller,
            run_id: Default::default(),
        }
    }

    pub fn controller(&self) -> JobController {
        self.controller.clone()
    }

    /// Calls started after this belong to `run_id` (for the run's `background_jobs`).
    pub fn set_run_id(&self, run_id: Option<String>) {
        *self.run_id.lock() = run_id;
    }
}

/// Whether `job` belongs to the caller of the call `call`: to its session (`owner`) when it has one; without a
/// session to its run (`run`); and with neither, to the call itself.
fn is_callers(job: &JobInfo, owner: &Option<String>, run: &Option<String>, call: &str) -> bool {
    match (owner, run) {
        (Some(_), _) => job.owner == *owner,
        (None, Some(_)) => job.owner.is_none() && job.run_id == *run,
        (None, None) => job.owner.is_none() && job.run_id.is_none() && job.call_id == call,
    }
}

fn shell_job(j: &JobInfo) -> ShellJob {
    ShellJob {
        job_id: j.id.clone(),
        pid: j.pid,
        command: j.command.clone(),
    }
}

#[async_trait]
impl ShellLauncher for SupervisorLauncher {
    async fn run(&self, request: ShellCallRequest) -> Result<ShellCallOutcome, String> {
        let mut req = CallRequest::bash(
            request.call_id.clone(),
            request.command.clone(),
            request.shell.clone(),
            request.cwd.clone(),
            request.output_path.clone(),
        );
        req.env = request
            .env
            .iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        req.timeout = Some(request.timeout);
        // The launcher's run (`ish code run`), else the run the call is made in ([`super::with_job_run`]).
        if let Some(run_id) = self.run_id.lock().clone() {
            req.run_id = Some(run_id);
        }
        req.cpu_seconds = request.limits.cpu_time_seconds;
        req.memory_bytes = request.limits.memory_bytes;
        req.strict_cpu = request.limits.strict_cpu;
        req.strict_memory = request.limits.strict_memory;
        req.confinement = request.confinement;
        let (owner, run, call) = (req.owner.clone(), req.run_id.clone(), req.call_id.clone());
        // The background log's name is the caller's (`jobs/<call_id>.log` in the output folder).
        let out = self
            .controller
            .run_call_with_log(req, request.background_log_path.clone())
            .await
            .map_err(|e| e.to_string())?;
        let mut outcome = ShellCallOutcome {
            exit_code: out.exit_code.or(out.signal.map(|s| -s)),
            timed_out: out.timed_out,
            stopped_jobs: out
                .stopped
                .iter()
                .map(|s| ShellJob {
                    job_id: String::new(),
                    pid: s.pid,
                    command: s.command.clone(),
                })
                .collect(),
            // The caller's jobs that still run (shown after a timeout), from the controller's own state: no
            // other session's or run's, and nothing to ask a supervisor for.
            running_jobs: self
                .controller
                .jobs_now()
                .iter()
                .filter(|j| is_callers(j, &owner, &run, &call) && j.state != JobState::Exited)
                .map(shell_job)
                .collect(),
            warnings: out.warnings.clone(),
        };
        if out.timed_out {
            // Stopped processes are the call's own group; name them by the jobs table where known.
            for s in outcome.stopped_jobs.iter_mut() {
                if s.command.is_empty() {
                    s.command = request.command.clone();
                }
            }
        }
        Ok(outcome)
    }

    fn confines(&self) -> bool {
        cfg!(unix)
    }
}
