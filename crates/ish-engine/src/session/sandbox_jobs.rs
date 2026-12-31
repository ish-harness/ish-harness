//! The job host of sessions whose agent works in separate sandboxes (containers, or an application's own), beside
//! those of this machine.
//!
//! A job of a separate sandbox is a process there: it is listed, ended and taken over through its sandbox, and its
//! number is never given to the controllers of this machine's processes ([`SupervisedJobs`]).

use super::jobs::{job_not_found, JobEnd, JobHost, JobNotice, JobsEnded};
use super::store::JobRecord;
use super::supervised_jobs::{block, end_error, signal_name, SupervisedJobs};
use ish_caps::backend::SeparateSandbox;
use ish_caps::jobs::{JobEvent, JobInfo as CapsJob, JobState, Tracking};
use ish_data_plane::events::{JobInfo, UiError};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;

/// The member of [`JobRecord::control`] that says in which of the agent's separate sandboxes a job is.
const SEPARATE: &str = "separate_sandbox";

pub struct SandboxJobs {
    machine: Arc<SupervisedJobs>,
    sandboxes: Vec<SeparateSandbox>,
}

fn info(job: &CapsJob) -> JobInfo {
    JobInfo {
        job_id: job.id.clone(),
        pid: i64::from(job.pid),
        command: job.command.clone(),
        started_at: job.started_at as i64,
        state: if job.state == JobState::Exited {
            "exited"
        } else {
            "running"
        }
        .into(),
        exit_code: job.exit_code.map(i64::from),
        tracking: None,
        log_path: None,
    }
}

fn control(sandbox: usize) -> Option<Value> {
    Some(json!({SEPARATE: sandbox}))
}

/// The separate sandbox a recorded job is in; `None` for a job of this machine.
fn sandbox_of(record: &JobRecord) -> Option<u64> {
    record.control.as_ref()?.get(SEPARATE)?.as_u64()
}

/// What a session hears of `event` of the separate sandbox `sandbox`; `None` for a job of no session.
fn notice(event: JobEvent, sandbox: usize) -> Option<JobNotice> {
    match event {
        JobEvent::Started(job) => Some(JobNotice::Started {
            session_id: job.owner.clone()?,
            job: info(&job),
            start_token: None,
            control: control(sandbox),
            procs: Vec::new(),
        }),
        JobEvent::Updated(job) => Some(JobNotice::Updated {
            session_id: job.owner.clone()?,
            job: info(&job),
            control: control(sandbox),
            procs: Vec::new(),
        }),
        JobEvent::Ended {
            job_id,
            owner,
            exit_code,
            signal,
        } => Some(JobNotice::Ended {
            session_id: owner?,
            job_id,
            exit_code: exit_code.map(i64::from),
            signal: signal_name(signal),
        }),
        JobEvent::Warning {
            code,
            message,
            pids,
            owner,
        } => Some(JobNotice::Warning {
            session_id: owner?,
            code,
            message,
            pids,
        }),
    }
}

/// `record` as the sandbox knows its jobs.
fn recorded_job(session_id: &str, record: &JobRecord) -> CapsJob {
    CapsJob {
        id: record.job_id.clone(),
        call_id: String::new(),
        run_id: None,
        owner: Some(session_id.to_string()),
        pid: u32::try_from(record.pid).unwrap_or_default(),
        pgid: None,
        command: record.command.clone(),
        started_at: record.started_at.max(0) as u64,
        state: JobState::Running,
        exit_code: None,
        signal: None,
        tracking: Tracking::ProcessGroup,
        unattributed: false,
        log_path: None,
        procs: Vec::new(),
    }
}

impl SandboxJobs {
    pub fn new(machine: Arc<SupervisedJobs>, sandboxes: Vec<SeparateSandbox>) -> Arc<Self> {
        for (at, sandbox) in sandboxes.iter().enumerate() {
            let machine = Arc::downgrade(&machine);
            sandbox.jobs().add_event_sink(move |event| {
                let Some(machine) = machine.upgrade() else {
                    return false;
                };
                if let Some(notice) = notice(event, at) {
                    machine.tell(notice);
                }
                true
            });
        }
        Arc::new(SandboxJobs { machine, sandboxes })
    }

    /// The running jobs of `session_id` in separate sandboxes, as last known.
    fn running(&self, session_id: &str) -> Vec<(&SeparateSandbox, CapsJob)> {
        self.sandboxes
            .iter()
            .flat_map(|sandbox| {
                let jobs = sandbox.jobs().jobs_now();
                jobs.into_iter().map(move |job| (sandbox, job))
            })
            .filter(|(_, job)| {
                job.owner.as_deref() == Some(session_id) && job.state != JobState::Exited
            })
            .collect()
    }
}

impl SandboxJobs {
    /// Takes on the recorded `jobs`, each in the sandbox that has it; the ids of those that still run. The place a
    /// sandbox had in the agent's list does not name it: an application may list them in another order next time, so
    /// each is asked. A job no sandbox has while some give no answer may be in any of those: they are asked again until
    /// one has it or all say they do not.
    async fn adopt_apart(&self, session_id: &str, mut jobs: Vec<&JobRecord>) -> Vec<String> {
        let mut found: Vec<Vec<&JobRecord>> = vec![Vec::new(); self.sandboxes.len()];
        // Those no sandbox has said it has, each at the one of the silent sandboxes that holds it meanwhile.
        let mut open: Vec<Vec<&JobRecord>> = found.clone();
        let mut mute = Vec::new();
        if self.sandboxes.len() > 1 {
            for (at, sandbox) in self.sandboxes.iter().enumerate() {
                if jobs.is_empty() {
                    break;
                }
                let ids: Vec<String> = jobs.iter().map(|job| job.job_id.clone()).collect();
                let Some(running) = sandbox.running_jobs(session_id, &ids).await else {
                    mute.push(at);
                    continue;
                };
                let (here, rest) =
                    (jobs.into_iter()).partition::<Vec<_>, _>(|job| running.contains(&job.job_id));
                (found[at], jobs) = (here, rest);
            }
            for job in jobs {
                let noted = (mute.iter()).find(|at| sandbox_of(job) == Some(**at as u64));
                if let Some(at) = noted.or(mute.first()) {
                    open[*at].push(job);
                }
            }
        } else if let Some(only) = found.first_mut() {
            *only = jobs;
        }
        let mut alive = Vec::new();
        for (at, (found, open)) in found.into_iter().zip(open).enumerate() {
            let others: Vec<SeparateSandbox> = (mute.iter())
                .filter(|other| **other != at)
                .map(|other| self.sandboxes[*other].clone())
                .collect();
            for (jobs, or_in) in [(found, Vec::new()), (open, others)] {
                if jobs.is_empty() {
                    continue;
                }
                let jobs = jobs.iter().map(|job| recorded_job(session_id, job));
                let sandbox = &self.sandboxes[at];
                alive.extend(sandbox.adopt_jobs(session_id, jobs.collect(), &or_in).await);
            }
        }
        alive
    }
}

impl JobHost for SandboxJobs {
    fn subscribe(&self) -> broadcast::Receiver<JobNotice> {
        self.machine.subscribe()
    }

    fn opened(&self, session_id: &str, folders: &[String]) {
        SeparateSandbox::session_opened(&self.sandboxes, session_id, folders);
    }

    fn list(&self, session_id: &str) -> Vec<JobInfo> {
        let mut jobs = self.machine.list(session_id);
        jobs.extend(self.running(session_id).iter().map(|(_, job)| info(job)));
        jobs.sort_by(|a, b| (a.started_at, &a.job_id).cmp(&(b.started_at, &b.job_id)));
        jobs
    }

    fn now(&self, session_id: &str) -> Vec<JobNotice> {
        let mut now = self.machine.now(session_id);
        for (at, sandbox) in self.sandboxes.iter().enumerate() {
            for job in sandbox.jobs().jobs_now() {
                if job.owner.as_deref() != Some(session_id) {
                    continue;
                }
                let ended = (job.state == JobState::Exited).then(|| JobEvent::Ended {
                    job_id: job.id.clone(),
                    owner: job.owner.clone(),
                    exit_code: job.exit_code,
                    signal: job.signal,
                });
                let events = [Some(JobEvent::Started(job)), ended];
                now.extend(events.into_iter().flatten().filter_map(|it| notice(it, at)));
            }
        }
        now
    }

    fn end(&self, session_id: &str, job_id: &str) -> Result<JobEnd, UiError> {
        // (also one that is recorded as ended because its sandbox was silent: it may still run)
        let held = self.sandboxes.iter().find(|sandbox| {
            let jobs = sandbox.jobs();
            jobs.may_run(job_id)
                && (jobs.jobs_now().iter())
                    .any(|job| job.id == job_id && job.owner.as_deref() == Some(session_id))
        });
        let Some(sandbox) = held else {
            return self.machine.end(session_id, job_id);
        };
        let ended = block(async { sandbox.jobs().end_job(job_id).await })
            .map_err(|error| end_error(job_id, error))?;
        if ended.owner.as_deref() != Some(session_id) {
            return Err(job_not_found(job_id));
        }
        Ok(JobEnd {
            job_id: job_id.to_string(),
            exit_code: ended.exit_code.map(i64::from),
            signal: signal_name(ended.signal),
        })
    }

    /// The session ends for good, and its sandboxes with it.
    fn end_all(&self, session_id: &str, within: Duration) -> JobsEnded {
        let running = self.running(session_id);
        // At the same time: none of them waits for another's processes.
        let mut done = std::thread::scope(|scope| {
            let closing: Vec<_> = (self.sandboxes.iter())
                .map(|sandbox| {
                    scope.spawn(move || block(async { sandbox.close_session(session_id).await }))
                })
                .collect();
            let mut done = self.machine.end_all(session_id, within);
            for closed in closing {
                // Said by the close itself: a notice could come after the session's last event.
                done.warnings.extend(
                    closed
                        .join()
                        .unwrap_or_else(|p| std::panic::resume_unwind(p)),
                );
            }
            done
        });
        let still = self.running(session_id);
        for (_, job) in running {
            if still.iter().any(|(_, other)| other.id == job.id) {
                done.left.push(job.pid);
            } else {
                done.ended.push(JobEnd {
                    job_id: job.id,
                    exit_code: None,
                    signal: signal_name(Some(15)),
                });
            }
        }
        done
    }

    fn cancel_calls(&self, session_id: &str) {
        self.machine.cancel_calls(session_id);
    }

    fn adopt(&self, session_id: &str, recorded: &[JobRecord]) -> Vec<JobRecord> {
        let (separate, machine): (Vec<JobRecord>, Vec<JobRecord>) = recorded
            .iter()
            .cloned()
            .partition(|job| sandbox_of(job).is_some());
        let mut checked = self.machine.adopt(session_id, &machine);
        if separate.is_empty() {
            return checked;
        }
        let open = separate.iter().filter(|job| job.state != "exited");
        let alive = block(self.adopt_apart(session_id, open.collect()));
        checked.extend(separate.into_iter().map(|mut record| {
            let runs = alive.contains(&record.job_id);
            record.state = if runs { "orphaned" } else { "exited" }.into();
            record
        }));
        checked
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::session::{
        FnSessionFactory, LoadOptions, SessionFiles, SessionHost, SessionHostConfig,
        SessionOptions, SessionStore, SettingsChange,
    };
    use ish_caps::backend::{
        BackendCommand, BackendError, BackendOutput, ContainerOptions, ContainerPlaces, FileError,
        SandboxBackend, SandboxPlaces, SeparateSettings, Upload,
    };

    /// The sandbox of a session has the folders the session has: from its start on, and other ones after a load that
    /// names them. No container is started for it.
    #[tokio::test]
    async fn a_session_gives_its_folders_to_its_sandbox() {
        let base = tempfile::tempdir().unwrap();
        let base = base.path().canonicalize().unwrap();
        let folder = |name: &str| {
            let path = base.join(name);
            std::fs::create_dir_all(&path).unwrap();
            path.to_str().unwrap().to_string()
        };
        let options = ContainerOptions {
            mount_workspace: true,
            ..ContainerOptions::new("img:1")
        };
        let places = ContainerPlaces::new(options, &[])
            .unwrap()
            .with_records(base.join("records"));
        let settings = SeparateSettings {
            working_dir: "/workspace".into(),
            default_timeout: None,
            folders: Vec::new(),
        };
        let sandbox = SeparateSandbox::new(Arc::new(places), settings).unwrap();
        let mut factory =
            FnSessionFactory::new(|_| Err(UiError::invalid_request("no turns in this test")));
        factory.files = SessionFiles::Sandbox(sandbox.clone());
        let asked = sandbox.clone();
        factory.folder = Some(Arc::new(move |cwd: &str| {
            asked.session_folder(cwd).map_err(UiError::invalid_argument)
        }));
        let host = SessionHost::new(SessionHostConfig {
            store: Arc::new(SessionStore::open_in_memory().unwrap()),
            factory: Arc::new(factory),
            jobs: SandboxJobs::new(SupervisedJobs::new(), vec![sandbox.clone()]),
        });
        let start = |cwd: String, extra: String| {
            host.start_session(SessionOptions {
                cwd: Some(cwd),
                settings: SettingsChange {
                    additional_folders: Some(vec![extra]),
                    ..SettingsChange::default()
                },
                ..SessionOptions::default()
            })
        };
        let missing = base.join("missing").to_str().unwrap().to_string();
        assert!(start(missing.clone(), folder("a")).await.is_err());
        assert!(start(folder("a"), missing).await.is_err());
        let session = start(folder("a"), folder("bb")).await.unwrap();
        let has = || -> Vec<String> {
            let mounts = sandbox.mounts(Some(session.id()));
            mounts.into_iter().map(|mount| mount.target).collect()
        };
        assert_eq!(has(), [folder("a"), folder("bb")]);
        let moved = LoadOptions {
            cwd: Some(folder("ccc")),
            ..LoadOptions::default()
        };
        // open, it keeps the folders its container has
        let refused = host.load_session_with(session.id(), moved.clone()).await;
        let refused = refused.map(|_| ()).unwrap_err();
        assert_eq!(refused.details["reason"], "container_started");
        assert_eq!(has(), [folder("a"), folder("bb")]);
        host.close_session(session.id()).await.unwrap();
        host.load_session_with(session.id(), moved).await.unwrap();
        assert_eq!(has(), [folder("bb"), folder("ccc")]);
    }

    /// A sandbox of the application that runs the calls `0`; `None`: it gives no answer.
    #[derive(Debug)]
    struct Holds(std::sync::Mutex<Option<&'static [&'static str]>>);

    #[async_trait::async_trait]
    impl SandboxBackend for Holds {
        async fn execute(&self, asked: BackendCommand) -> Result<BackendOutput, BackendError> {
            let Some(calls) = *self.0.lock().unwrap() else {
                return Err(BackendError::Failed("no answer".into()));
            };
            let from = asked.command.find("#ISH-").unwrap();
            let mark = asked.command[from..].split(' ').next().unwrap();
            let held = calls.iter().filter(|call| asked.command.contains(*call));
            let mut output: String = held
                .map(|call| format!("{mark} alive {call} 5\n"))
                .collect();
            output.push_str(&format!("{mark} end\n"));
            Ok(BackendOutput {
                output,
                exit_code: 0,
                truncated: false,
            })
        }

        async fn upload_files(
            &self,
            _: Vec<Upload>,
        ) -> Result<Vec<Result<(), FileError>>, BackendError> {
            Ok(Vec::new())
        }

        async fn download_files(
            &self,
            _: Vec<String>,
        ) -> Result<Vec<Result<Vec<u8>, FileError>>, BackendError> {
            Ok(Vec::new())
        }
    }

    #[derive(Debug)]
    struct Places(Arc<Holds>);

    #[async_trait::async_trait]
    impl SandboxPlaces for Places {
        fn place(&self, _: Option<&str>) -> Arc<dyn SandboxBackend> {
            self.0.clone()
        }
        fn per_session(&self) -> bool {
            true
        }
        async fn close_session(&self, _: &str) -> Vec<String> {
            Vec::new()
        }
        async fn rest_session(&self, _: &str) {}
        async fn close(&self) -> Vec<String> {
            Vec::new()
        }
    }

    fn holding(held: Option<&'static [&'static str]>) -> Arc<Holds> {
        Arc::new(Holds(std::sync::Mutex::new(held)))
    }

    fn separate(holds: &Arc<Holds>) -> SeparateSandbox {
        let settings = SeparateSettings {
            working_dir: "/workspace".into(),
            default_timeout: None,
            folders: Vec::new(),
        };
        SeparateSandbox::new(Arc::new(Places(holds.clone())), settings).unwrap()
    }

    fn record(call: &str, at: u64) -> JobRecord {
        JobRecord {
            job_id: format!("job-{call}"),
            pid: 5,
            command: "sleep 9".into(),
            started_at: 0,
            start_token: None,
            state: "running".into(),
            exit_code: None,
            signal: None,
            tracking: None,
            control: Some(json!({SEPARATE: at})),
            procs: Vec::new(),
            log_path: None,
        }
    }

    /// Two sandboxes give no answer, so which has the job is open: it ends only when neither has it.
    #[test]
    fn a_job_no_sandbox_answered_for_ends_only_when_none_of_them_has_it() {
        let (first, second) = (holding(None), holding(None));
        let sandboxes = vec![separate(&first), separate(&second)];
        let host = SandboxJobs::new(SupervisedJobs::new(), sandboxes.clone());
        assert_eq!(host.adopt("s", &[record("aaaa", 0)])[0].state, "orphaned");
        let ask = || {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            for sandbox in &sandboxes {
                runtime.block_on(sandbox.jobs().jobs());
            }
        };
        // the place the record names answers without it, the other one not yet
        *first.0.lock().unwrap() = Some(&[]);
        ask();
        assert_eq!(host.list("s").len(), 1, "ended while it may still run");
        *second.0.lock().unwrap() = Some(&["aaaa"]);
        ask();
        assert_eq!(host.list("s").len(), 1);
        *second.0.lock().unwrap() = Some(&[]);
        ask();
        assert!(host.list("s").is_empty());
    }

    /// An application may list its sandboxes in another order after a restart: a job is looked for in each, not at the
    /// place its record names.
    #[test]
    fn a_job_is_taken_over_in_the_sandbox_that_has_it() {
        let sandbox = |held| separate(&holding(held));
        let states = |sandboxes: Vec<SeparateSandbox>, records: &[JobRecord]| -> Vec<String> {
            let host = SandboxJobs::new(SupervisedJobs::new(), sandboxes);
            let checked = host.adopt("s", records);
            checked.into_iter().map(|record| record.state).collect()
        };
        let moved = [record("aaaa", 0), record("bbbb", 1), record("cccc", 0)];
        let listed = vec![sandbox(Some(&["bbbb"])), sandbox(Some(&["aaaa"]))];
        assert_eq!(states(listed, &moved), ["orphaned", "orphaned", "exited"]);
        // One gives no answer: a job no other has may be in it.
        let listed = vec![sandbox(None), sandbox(Some(&["aaaa"]))];
        assert_eq!(states(listed, &moved[..2]), ["orphaned", "orphaned"]);
        // Fewer sandboxes than before.
        let listed = vec![sandbox(Some(&["bbbb"]))];
        assert_eq!(states(listed, &moved[1..2]), ["orphaned"]);
    }
}
