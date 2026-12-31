//! Background jobs inside a separate sandbox: what `bash` calls left running there.
//!
//! They are kept apart from the jobs of this machine ([`crate::jobs::JobController`]) on purpose: a process number
//! of a sandbox means another process here, so nothing of this module is ever given to code that signals processes
//! of this machine. A job is ended by a command inside its own sandbox.

use super::script;
use super::{BackendCommand, BackendError, SandboxBackend};
use crate::file_tools::short_id;
use crate::jobs::{JobError, JobEvent, JobInfo, JobState, RunEnd, Tracking};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

/// How long a question about jobs, or ending one, may take.
const ASK: Duration = Duration::from_secs(30);
/// The jobs of a sandbox that gave no answer this often in a row, over at least this long, count as ended.
const SILENT_TIMES: u32 = 4;
const SILENT_FOR: Duration = Duration::from_secs(90);
/// Calls whose jobs all ended are forgotten beyond this many.
const ENDED_KEPT: usize = 256;

#[derive(Debug)]
struct Call {
    /// The call's own name in its sandbox.
    id: String,
    /// The sandbox the call ran in. More than one for a job of an earlier process when those that may have it gave
    /// no answer: each is asked until one has it or all say they do not.
    places: Vec<Arc<dyn SandboxBackend>>,
    job: JobInfo,
    /// Since when its sandbox gives no answer, and how often it was asked since.
    silent: Option<(tokio::time::Instant, u32)>,
    /// Recorded as ended because of that silence alone: it may still run, so it is still asked about and still ended.
    lost: bool,
}

impl Call {
    /// Whether it may run in its sandbox.
    fn may_run(&self) -> bool {
        self.job.state != JobState::Exited || self.lost
    }
}

/// Told what happens to jobs; `false` when it wants to hear no more.
type Sink = Arc<dyn Fn(JobEvent) -> bool + Send + Sync>;

/// A call to end: its id, where it may run and the number of its process there.
type Wanted = (String, Vec<Arc<dyn SandboxBackend>>, u32);

#[derive(Default)]
pub(crate) struct Shared {
    calls: Mutex<Vec<Call>>,
    sinks: Mutex<Vec<Sink>>,
    /// Someone looks from time to time whether the running ones ended.
    watched: AtomicBool,
}

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shared")
            .field("calls", &self.calls)
            .finish_non_exhaustive()
    }
}

/// The background jobs of one separate sandbox, of all its sessions.
#[derive(Clone, Debug, Default)]
pub struct SeparateJobs {
    shared: Arc<Shared>,
}

/// Ends what call `id` runs in `place`; the numbers (inside the sandbox) of the processes that survived.
pub(super) async fn end_call(
    place: &dyn SandboxBackend,
    id: &str,
) -> Result<Vec<u32>, BackendError> {
    let mark = short_id();
    let done = place.execute(command(script::end(&mark, id))).await?;
    let answer = script::answer(&mark, &done.output)
        .ok_or_else(|| BackendError::Failed("the sandbox gave no answer".into()))?;
    Ok(answer
        .lines
        .iter()
        .filter_map(|line| line.strip_prefix("left"))
        .flat_map(numbers)
        .collect())
}

/// Which of the calls `ids` have a live process in `place`; `None` when it gives no answer. One that is stopped or
/// gone runs none, and nothing is started by asking.
pub(super) async fn running_calls(
    place: &dyn SandboxBackend,
    ids: &[String],
) -> Option<Vec<String>> {
    match place.up().await {
        Ok(true) => {}
        Ok(false) => return Some(Vec::new()),
        Err(_) => return None,
    }
    let question = short_id();
    match place.execute(command(script::alive(&question, ids))).await {
        Ok(done) => script::answer(&question, &done.output).map(|answer| {
            (answer.lines.iter())
                .filter_map(|line| line.strip_prefix("alive "))
                .filter_map(|line| line.split_once(' '))
                .filter(|(_, pids)| !pids.trim().is_empty())
                .map(|(id, _)| id.to_string())
                .collect()
        }),
        Err(BackendError::Gone(_)) => Some(Vec::new()),
        Err(_) => None,
    }
}

fn numbers(text: &str) -> Vec<u32> {
    text.split_whitespace()
        .filter_map(|n| n.parse().ok())
        .collect()
}

fn command(text: String) -> BackendCommand {
    BackendCommand {
        command: text,
        timeout: ASK,
    }
}

impl SeparateJobs {
    pub(crate) fn upgrade(shared: &std::sync::Weak<Shared>) -> Option<Self> {
        shared.upgrade().map(|shared| Self { shared })
    }

    /// Notes that call `id` returned and left `pid` running.
    pub(super) fn note(
        &self,
        place: Arc<dyn SandboxBackend>,
        id: &str,
        pid: u32,
        command: &str,
    ) -> JobInfo {
        let job = JobInfo {
            id: format!("job-{id}"),
            call_id: format!("bash-{id}"),
            run_id: crate::jobs::current_job_run(),
            owner: crate::jobs::current_job_owner().map(|owner| owner.id),
            pid,
            pgid: None,
            command: command.to_string(),
            started_at: crate::jobs::now_ms(),
            state: JobState::Running,
            exit_code: None,
            signal: None,
            tracking: Tracking::ProcessGroup,
            unattributed: false,
            log_path: None,
            procs: Vec::new(),
        };
        crate::jobs::of_run::separate(job.run_id.as_deref(), &self.shared);
        let mut calls = self.shared.calls.lock();
        let ended = calls.iter().filter(|c| !c.may_run()).count();
        if ended >= ENDED_KEPT {
            if let Some(oldest) = calls.iter().position(|c| !c.may_run()) {
                calls.remove(oldest);
            }
        }
        calls.push(Call {
            id: id.to_string(),
            places: vec![place],
            job: job.clone(),
            silent: None,
            lost: false,
        });
        drop(calls);
        self.emit(JobEvent::Started(job.clone()));
        self.watch();
        job
    }

    /// Takes on a job an earlier process noted; [`refresh`](Self::refresh) tells whether it still runs.
    pub(super) fn adopt(&self, places: Vec<Arc<dyn SandboxBackend>>, job: JobInfo) {
        let Some(id) = job.id.strip_prefix("job-").map(str::to_string) else {
            return;
        };
        let mut calls = self.shared.calls.lock();
        if calls.iter().all(|call| call.id != id) {
            calls.push(Call {
                id,
                places,
                job,
                silent: None,
                lost: false,
            });
        }
        drop(calls);
        self.watch();
    }

    /// Tells `sink` of every job that starts and ends, until it answers `false`.
    pub fn add_event_sink(&self, sink: impl Fn(JobEvent) -> bool + Send + Sync + 'static) {
        self.shared.sinks.lock().push(Arc::new(sink));
    }

    fn emit(&self, event: JobEvent) {
        let sinks = self.shared.sinks.lock().clone();
        let done: Vec<Sink> = sinks
            .into_iter()
            .filter(|sink| !sink(event.clone()))
            .collect();
        if !done.is_empty() {
            let mut sinks = self.shared.sinks.lock();
            sinks.retain(|sink| !done.iter().any(|gone| Arc::ptr_eq(sink, gone)));
        }
    }

    fn any_running(&self) -> bool {
        let calls = self.shared.calls.lock();
        calls.iter().any(Call::may_run)
    }

    /// Looks after the running jobs until all ended: soon at first, then twice a minute.
    fn watch(&self) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if self.shared.watched.swap(true, Ordering::SeqCst) {
            return;
        }
        let shared: Weak<Shared> = Arc::downgrade(&self.shared);
        runtime.spawn(async move {
            let mut wait = Duration::from_secs(1);
            loop {
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(Duration::from_secs(30));
                let Some(shared) = shared.upgrade() else {
                    return;
                };
                let jobs = SeparateJobs { shared };
                jobs.refresh().await;
                if !jobs.any_running() {
                    jobs.shared.watched.store(false, Ordering::SeqCst);
                    // One that was noted just before is watched again.
                    if !jobs.any_running() || jobs.shared.watched.swap(true, Ordering::SeqCst) {
                        return;
                    }
                    wait = Duration::from_secs(1);
                }
            }
        });
    }

    /// The call `id` ended.
    fn ended(&self, id: &str, signal: Option<i32>) {
        let mut calls = self.shared.calls.lock();
        let Some(call) = calls.iter_mut().find(|call| call.id == id) else {
            return;
        };
        call.lost = false;
        if call.job.state == JobState::Exited {
            return;
        }
        call.job.state = JobState::Exited;
        call.job.signal = signal;
        let event = JobEvent::Ended {
            job_id: call.job.id.clone(),
            owner: call.job.owner.clone(),
            exit_code: None,
            signal,
        };
        drop(calls);
        self.emit(event);
    }

    /// Forgets the jobs of session `owner`, whose sandbox was removed: they ended with it.
    pub fn sandbox_removed(&self, owner: &str) {
        let mine: Vec<String> = self
            .shared
            .calls
            .lock()
            .iter()
            .filter(|call| call.job.owner.as_deref() == Some(owner))
            .map(|call| call.id.clone())
            .collect();
        for id in mine {
            self.ended(&id, Some(9));
        }
    }

    /// Asks each sandbox which of its jobs still run. A sandbox that is gone or stopped took its jobs with it.
    pub async fn refresh(&self) {
        let mut asked: Vec<(Arc<dyn SandboxBackend>, Vec<String>)> = Vec::new();
        let mut waiting: Vec<String> = Vec::new();
        for call in self.shared.calls.lock().iter() {
            if !call.may_run() {
                continue;
            }
            waiting.push(call.id.clone());
            for place in &call.places {
                match asked.iter_mut().find(|(one, _)| Arc::ptr_eq(one, place)) {
                    Some((_, ids)) => ids.push(call.id.clone()),
                    None => asked.push((place.clone(), vec![call.id.clone()])),
                }
            }
        }
        let mut answers = Vec::with_capacity(asked.len());
        for (place, ids) in asked {
            let running = running_calls(place.as_ref(), &ids).await;
            if let Some(running) = running {
                answers.push((place, ids, running));
            }
        }
        for id in waiting {
            let mut here = None;
            let mut not_in = Vec::new();
            for (place, ids, running) in &answers {
                if running.contains(&id) {
                    here = Some(place.clone());
                } else if ids.contains(&id) {
                    not_in.push(place.clone());
                }
            }
            let runs = here.is_some();
            let gone = {
                let mut calls = self.shared.calls.lock();
                let Some(call) = calls.iter_mut().find(|call| call.id == id) else {
                    continue;
                };
                match here {
                    Some(here) => call.places = vec![here],
                    None => (call.places)
                        .retain(|place| !not_in.iter().any(|no| Arc::ptr_eq(no, place))),
                }
                call.places.is_empty()
            };
            let ids = [id];
            if runs {
                self.answered(&ids);
                self.found(&ids, &ids);
            } else if gone {
                self.answered(&ids);
                self.found(&ids, &[]);
                self.ended(&ids[0], None);
            } else {
                self.silent(&ids, tokio::time::Instant::now());
            }
        }
    }

    /// The sandbox of the jobs `ids` gave no answer. Once that says nothing about them; when it goes on, nothing is there
    /// that runs them, as far as anybody can tell, and they count as ended.
    fn silent(&self, ids: &[String], now: tokio::time::Instant) {
        let mut over = Vec::new();
        for call in self.shared.calls.lock().iter_mut() {
            if ids.contains(&call.id) {
                let (since, times) = call.silent.get_or_insert((now, 0));
                *times += 1;
                if *times >= SILENT_TIMES && now - *since >= SILENT_FOR {
                    over.push(call.id.clone());
                }
            }
        }
        for id in over {
            self.presumed_ended(&id);
        }
    }

    /// Records call `id` as ended without knowing that it did.
    fn presumed_ended(&self, id: &str) {
        let runs = |call: &Call| call.id == id && call.job.state != JobState::Exited;
        if !self.shared.calls.lock().iter().any(runs) {
            return;
        }
        self.ended(id, None);
        if let Some(call) = self
            .shared
            .calls
            .lock()
            .iter_mut()
            .find(|call| call.id == id)
        {
            call.lost = true;
        }
    }

    /// The sandbox lists these of its jobs as running: one that was presumed ended runs after all.
    fn found(&self, ids: &[String], running: &[String]) {
        let mut back = Vec::new();
        for call in self.shared.calls.lock().iter_mut() {
            if !call.lost || !ids.contains(&call.id) {
                continue;
            }
            call.lost = false;
            if running.contains(&call.id) {
                call.job.state = JobState::Running;
                back.push(call.job.clone());
            }
        }
        for job in back {
            self.emit(JobEvent::Started(job));
        }
    }

    /// Whether job `job_id` may still run in its sandbox, also one that is recorded as ended.
    pub fn may_run(&self, job_id: &str) -> bool {
        let calls = self.shared.calls.lock();
        calls.iter().any(|c| c.job.id == job_id && c.may_run())
    }

    fn answered(&self, ids: &[String]) {
        for call in self.shared.calls.lock().iter_mut() {
            if ids.contains(&call.id) {
                call.silent = None;
            }
        }
    }

    /// Every job, running or ended, as last known.
    pub fn jobs_now(&self) -> Vec<JobInfo> {
        self.shared
            .calls
            .lock()
            .iter()
            .map(|c| c.job.clone())
            .collect()
    }

    /// Every job with its present state.
    pub async fn jobs(&self) -> Vec<JobInfo> {
        self.refresh().await;
        self.jobs_now()
    }

    /// Whether run `run_id` left a job.
    pub fn has_run(&self, run_id: &str) -> bool {
        self.shared
            .calls
            .lock()
            .iter()
            .any(|c| c.job.run_id.as_deref() == Some(run_id))
    }

    /// Ends one job and answers its last state.
    pub async fn end_job(&self, job_id: &str) -> Result<JobInfo, JobError> {
        self.refresh().await;
        let known = self.jobs_now().into_iter().find(|job| job.id == job_id);
        let job = known.ok_or_else(|| JobError::NotFound(job_id.to_string()))?;
        if !self.may_run(job_id) {
            return Ok(job);
        }
        let left = self.end_where(|job| job.id == job_id).await;
        let job = self
            .jobs_now()
            .into_iter()
            .find(|job| job.id == job_id)
            .unwrap_or(job);
        if !self.may_run(job_id) {
            Ok(job)
        } else {
            Err(JobError::NotEnded(format!(
                "job {job_id} did not end: processes {left:?} of its sandbox still run"
            )))
        }
    }

    /// Ends the running jobs `pick` selects; the processes that survived, by their number in their sandbox.
    async fn end_where(&self, pick: impl Fn(&JobInfo) -> bool) -> Vec<u32> {
        let wanted: Vec<Wanted> = self
            .shared
            .calls
            .lock()
            .iter()
            .filter(|c| c.may_run() && pick(&c.job))
            .map(|c| (c.id.clone(), c.places.clone(), c.job.pid))
            .collect();
        let mut survivors = Vec::new();
        for (id, places, pid) in wanted {
            let mut left = Vec::new();
            for place in places {
                match end_call(place.as_ref(), &id).await {
                    Ok(still) => left.extend(still),
                    Err(_) => left.push(pid),
                }
            }
            if left.is_empty() {
                self.ended(&id, Some(15));
            }
            survivors.extend(left);
        }
        survivors
    }

    /// Ends the jobs of session `owner`.
    pub async fn end_owned(&self, owner: &str) -> Vec<u32> {
        self.end_where(|job| job.owner.as_deref() == Some(owner))
            .await
    }

    /// Run `run_id` ended: its jobs end too, unless a session keeps them. Answers with the run's jobs.
    pub async fn finish_run(&self, run_id: &str, has_session: bool) -> RunEnd {
        let mine = |job: &JobInfo| job.run_id.as_deref() == Some(run_id);
        self.refresh().await;
        let left = if has_session {
            Vec::new()
        } else {
            self.end_where(|job| mine(job) && job.owner.is_none()).await
        };
        RunEnd {
            jobs: self.jobs_now().into_iter().filter(|j| mine(j)).collect(),
            left,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Nowhere;

    #[async_trait::async_trait]
    impl SandboxBackend for Nowhere {
        async fn execute(
            &self,
            _: BackendCommand,
        ) -> Result<super::super::BackendOutput, super::BackendError> {
            Err(BackendError::Unavailable("down".into()))
        }

        async fn upload_files(
            &self,
            _: Vec<super::super::Upload>,
        ) -> Result<Vec<Result<(), super::super::FileError>>, super::BackendError> {
            Err(BackendError::Unavailable("down".into()))
        }

        async fn download_files(
            &self,
            _: Vec<String>,
        ) -> Result<Vec<Result<Vec<u8>, super::super::FileError>>, super::BackendError> {
            Err(BackendError::Unavailable("down".into()))
        }
    }

    /// A job whose sandbox is silent is not running for ever, and one that answers again starts the count anew.
    #[tokio::test]
    async fn a_job_ends_when_its_sandbox_stays_silent() {
        let jobs = SeparateJobs::default();
        let running = || jobs.jobs_now()[0].state != JobState::Exited;
        jobs.note(Arc::new(Nowhere), "1", 7, "sleep 9");
        let ids = ["1".to_string()];
        jobs.refresh().await;
        assert!(running(), "one silence says nothing");
        let start = tokio::time::Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        for _ in 0..SILENT_TIMES {
            jobs.silent(&ids, after(1));
        }
        assert!(running(), "often, but not for long");
        jobs.answered(&ids);
        jobs.silent(&ids, after(200));
        jobs.silent(&ids, after(400));
        assert!(running(), "long, but not often");
        jobs.silent(&ids, after(401));
        jobs.silent(&ids, after(402));
        assert!(!running());
    }

    /// A sandbox that is silent while `down`, and then says that call `1` still runs until it is told to end it.
    #[derive(Debug, Default)]
    struct Returns {
        down: AtomicBool,
        ends: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl SandboxBackend for Returns {
        async fn execute(
            &self,
            asked: BackendCommand,
        ) -> Result<super::super::BackendOutput, super::BackendError> {
            if self.down.load(Ordering::SeqCst) {
                return Err(BackendError::Unavailable("down".into()));
            }
            // the mark the script's own lines carry
            let (head, _) = asked.command.split_once(" end\"").expect("an end line");
            let (_, mark) = head.rsplit_once('"').expect("its opening quote");
            let alive = if asked.command.contains(" alive $I") {
                format!("{mark} alive 1 7\n")
            } else {
                self.ends.fetch_add(1, Ordering::SeqCst);
                String::new()
            };
            Ok(super::super::BackendOutput {
                output: format!("{alive}{mark} end\n"),
                exit_code: 0,
                truncated: false,
            })
        }

        async fn upload_files(
            &self,
            _: Vec<super::super::Upload>,
        ) -> Result<Vec<Result<(), super::super::FileError>>, super::BackendError> {
            Err(BackendError::Unavailable("down".into()))
        }

        async fn download_files(
            &self,
            _: Vec<String>,
        ) -> Result<Vec<Result<Vec<u8>, super::super::FileError>>, super::BackendError> {
            Err(BackendError::Unavailable("down".into()))
        }
    }

    fn silenced(jobs: &SeparateJobs) {
        let ids = ["1".to_string()];
        let start = tokio::time::Instant::now();
        for seconds in [0, 100, 101, 102] {
            jobs.silent(&ids, start + Duration::from_secs(seconds));
        }
        assert_eq!(jobs.jobs_now()[0].state, JobState::Exited);
    }

    #[tokio::test]
    async fn a_job_recorded_as_ended_by_silence_is_still_reached() {
        // a kill, and the end of its session, reach it also while it is recorded as ended
        for owned in [false, true] {
            let place = Arc::new(Returns::default());
            let jobs = SeparateJobs::default();
            let mut job = jobs.note(place.clone(), "1", 7, "sleep 9");
            job.owner = Some("s".into());
            jobs.shared.calls.lock()[0].job.owner = job.owner.clone();
            place.down.store(true, Ordering::SeqCst);
            silenced(&jobs);
            place.down.store(false, Ordering::SeqCst);
            if owned {
                assert!(jobs.end_owned("s").await.is_empty());
            } else {
                assert!(jobs.end_where(|j| j.id == job.id).await.is_empty());
            }
            assert_eq!(place.ends.load(Ordering::SeqCst), 1);
            assert!(!jobs.may_run(&job.id));
        }
        // and the next answer of its sandbox lists it as running again
        let place = Arc::new(Returns::default());
        let jobs = SeparateJobs::default();
        jobs.note(place, "1", 7, "sleep 9");
        silenced(&jobs);
        jobs.refresh().await;
        assert_eq!(jobs.jobs_now()[0].state, JobState::Running);
    }
}
