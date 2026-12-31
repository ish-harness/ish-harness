//! Rust-native asynchronous subagent delegation tools.

use crate::subagents::{check_run_delegation, current_delegation, within_delegation};
use crate::turn_loop::{within_run_usage, UsageTotals};
use crate::usage_scopes::JobUsageScope;
use crate::{Agent, ToolBackend};
use async_trait::async_trait;
use ish_data_plane::protocols::AsyncJobStore;
use parking_lot::{Mutex, RwLock};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::task::JoinHandle;

/// Runs named Rust agents in the background and exposes durable job controls
/// through the same six tools as the language SDKs.
///
/// Usage: a job launched by a tool call of a run spends from that run while the run is going on.
/// What it uses before that run returns is in the run's totals (and counts against its
/// guardrails); what it uses after that is not. [`AsyncDelegationFleet::job_usage`] gives the
/// job's own usage, all of it, and the part already in the launching run's totals.
pub struct AsyncDelegationFleet {
    agents: RwLock<HashMap<String, Arc<Agent>>>,
    pub(crate) jobs: AsyncJobStore,
    tasks: Arc<Mutex<HashMap<String, JoinHandle<()>>>>,
    usages: Arc<Mutex<Usages>>,
}

/// The usage of each job: its live scope while it runs, its numbers alone once it has ended.
type Usages = HashMap<String, Kept>;

enum Kept {
    Running(JobUsageScope),
    Ended(JobUsage),
}

/// Dropped with the job's task (it finished, failed, panicked or was cancelled): the job's usage
/// scope is replaced by its numbers, so an ended job holds no run alive. (The scope's id is given
/// to nobody, so no run joins it later.)
struct EndsJobSpend(Arc<Mutex<Usages>>, String);

impl Drop for EndsJobSpend {
    fn drop(&mut self) {
        let mut usages = self.0.lock();
        let Some(kept) = usages.get_mut(&self.1) else {
            return;
        };
        if let Kept::Running(scope) = kept {
            scope.end();
            *kept = Kept::Ended(scope.usage());
        }
    }
}

/// Token and cost totals of a job's runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize)]
pub struct UsageCounts {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub cost_usd: f64,
    /// False when some call had no known price, so `cost_usd` leaves it out.
    pub cost_estimate_complete: bool,
}

impl UsageCounts {
    pub(crate) fn of(totals: UsageTotals) -> Self {
        Self {
            prompt_tokens: totals.prompt_tokens,
            completion_tokens: totals.completion_tokens,
            reasoning_tokens: totals.reasoning_tokens,
            total_tokens: totals.total_tokens(),
            cost_usd: totals.cost_usd,
            cost_estimate_complete: totals.cost_estimate_complete,
        }
    }
}

/// What a background job has used so far (all of it once the job has ended, also when it failed
/// or was cancelled).
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize)]
pub struct JobUsage {
    /// Everything the job used.
    pub total: UsageCounts,
    /// The part of `total` used before the run that launched the job returned: it is in that
    /// run's totals too. The rest is in no run's totals, except when that run was itself a nested
    /// run: then the nearest enclosing run that was still going counted it.
    pub in_launching_run: UsageCounts,
}

impl AsyncDelegationFleet {
    pub fn new(persistence_path: Option<&str>) -> Result<Self, String> {
        let jobs = match persistence_path {
            Some(path) => AsyncJobStore::open_sqlite(path)?,
            None => AsyncJobStore::new(),
        };
        Ok(Self {
            agents: RwLock::new(HashMap::new()),
            jobs,
            tasks: Arc::new(Mutex::new(HashMap::new())),
            usages: Arc::default(),
        })
    }

    pub fn register_subagent(&self, agent: Arc<Agent>) -> Result<(), String> {
        let name = agent.runner().config.agent_name.trim().to_string();
        if name.is_empty() {
            return Err("Subagent name must not be blank".into());
        }
        let mut agents = self.agents.write();
        if agents.contains_key(&name) {
            return Err(format!("Duplicate subagent name '{name}'"));
        }
        agents.insert(name, agent);
        Ok(())
    }

    pub fn tools(self: &Arc<Self>) -> Vec<Arc<dyn ToolBackend>> {
        [
            FleetToolKind::Launch,
            FleetToolKind::Check,
            FleetToolKind::Update,
            FleetToolKind::Cancel,
            FleetToolKind::List,
            FleetToolKind::Reconcile,
        ]
        .into_iter()
        .map(|kind| {
            Arc::new(FleetTool {
                fleet: Arc::clone(self),
                kind,
            }) as Arc<dyn ToolBackend>
        })
        .collect()
    }

    pub async fn close(&self) {
        let mut tasks = self.tasks.lock().drain().collect::<Vec<_>>();
        for (job_id, task) in &tasks {
            if self
                .jobs
                .get(job_id)
                .ok()
                .flatten()
                .and_then(|job| job.get("status").and_then(Value::as_str).map(str::to_owned))
                .as_deref()
                == Some("running")
            {
                let _ = self.jobs.cancel(job_id);
                task.abort();
            }
        }
        for (_, task) in tasks.drain(..) {
            let _ = task.await;
        }
    }

    /// The usage of job `job_id` so far; `None` for a job this fleet did not launch since it was
    /// opened (usage is not stored with the durable job record).
    pub fn job_usage(&self, job_id: &str) -> Option<JobUsage> {
        self.usages.lock().get(job_id).map(|kept| match kept {
            Kept::Running(scope) => scope.usage(),
            Kept::Ended(usage) => *usage,
        })
    }

    fn launch(&self, subagent_name: &str, prompt: &str) -> String {
        let Some(agent) = self.agents.read().get(subagent_name).cloned() else {
            let mut available = self.agents.read().keys().cloned().collect::<Vec<_>>();
            available.sort();
            return format!(
                "Error: Unknown subagent '{subagent_name}'. Available: {}",
                available.join(", ")
            );
        };
        // A job launched by a run is that run's child: the same limits as a `task` call.
        let parent = current_delegation();
        if let Some(parent) = &parent {
            if let Err(refusal) = check_run_delegation(subagent_name, parent) {
                return format!("Error: {}", refusal.message);
            }
        }
        let job = match self.jobs.create(subagent_name, prompt) {
            Ok(job) => job,
            Err(error) => return format!("Error: {error}"),
        };
        let job_id = job["job_id"].as_str().unwrap_or_default().to_string();
        let task_job_id = job_id.clone();
        let task_prompt = job["prompt"].as_str().unwrap_or(prompt).to_string();
        let jobs = self.jobs.clone();
        let task_id_for_cleanup = task_job_id.clone();
        let tasks = Arc::clone(&self.tasks);
        // The job runs on its own task, off the launching run's task: its usage reaches that
        // run through this scope, which also keeps the job's own totals.
        let job_scope = JobUsageScope::launch();
        let usage = job_scope.scope().expect("a job launched now is live");
        self.usages
            .lock()
            .insert(job_id.clone(), Kept::Running(job_scope));
        let ends_spend = EndsJobSpend(Arc::clone(&self.usages), job_id.clone());
        // So are the jobs its shell calls start: they keep the launching run's owner (its session), which lists
        // them and ends them at its close.
        let owner = ish_caps::jobs::current_job_owner();
        let run = ish_caps::jobs::current_job_run();
        // And what the turn may use binds the job's tools too, also once the turn has ended.
        let access = crate::access::current_detached();
        let reach = ish_caps::session_reach::carried();
        let masker = ish_caps::jobs::current_run_masker();
        let mut task_map = self.tasks.lock();
        let task = tokio::spawn(ish_caps::session_reach::within(
            reach,
            crate::access::within(access, async move {
                let _ends_spend = ends_spend;
                match ish_caps::jobs::with_job_owner(
                    owner,
                    ish_caps::jobs::with_job_run(
                        run,
                        ish_caps::jobs::with_output_masker(
                            masker,
                            within_run_usage(
                                usage,
                                within_delegation(
                                    parent,
                                    Box::pin(agent.run_with_trace_id(
                                        format!("async-subagent-{task_job_id}"),
                                        task_prompt,
                                    )),
                                ),
                            ),
                        ),
                    ),
                )
                .await
                {
                    Ok(result) => {
                        let _ = jobs.complete(&task_job_id, &result.content);
                    }
                    Err(error) => {
                        let _ = jobs.fail(&task_job_id, &error);
                    }
                }
                // The durable result is recorded before dropping the completed
                // task handle, so long-lived fleets do not retain one per job.
                tasks.lock().remove(&task_id_for_cleanup);
            }),
        ));
        task_map.insert(job_id.clone(), task);
        drop(task_map);
        format!("Subagent '{subagent_name}' launched in background with job_id: '{job_id}'.")
    }

    fn describe(&self, job_id: &str) -> String {
        let Ok(Some(job)) = self.jobs.get(job_id) else {
            return format!("Error: No job found with id '{job_id}'.");
        };
        let name = job["subagent_name"].as_str().unwrap_or("unknown");
        let status = job["status"].as_str().unwrap_or("unknown");
        let elapsed = elapsed_seconds(&job);
        match status {
            "running" => format!("Job '{job_id}' ({name}) is still RUNNING. (Elapsed: {elapsed:.1}s)"),
            "completed" => format!(
                "Job '{job_id}' COMPLETED in {elapsed:.1}s.\nResult:\n{}",
                job["result"].as_str().unwrap_or_default()
            ),
            "failed" => format!(
                "Job '{job_id}' FAILED with error: {}",
                job["error"].as_str().unwrap_or_default()
            ),
            "interrupted" => format!(
                "Job '{job_id}' was INTERRUPTED before its result was recorded. Verify external effects, then use reconcile_subagent to record the outcome. Details: {}",
                job["error"].as_str().unwrap_or_default()
            ),
            "cancelled" => format!("Job '{job_id}' is CANCELLED."),
            other => format!("Job '{job_id}' has unknown status '{other}'."),
        }
    }

    fn update(&self, job_id: &str, message: &str) -> String {
        match self.jobs.update_prompt(job_id, message) {
            Ok(_) => format!("Successfully sent update to job '{job_id}'."),
            Err(error) => format!("Error: {error}."),
        }
    }

    fn cancel(&self, job_id: &str) -> String {
        let Ok(Some(job)) = self.jobs.get(job_id) else {
            return format!("Error: No job found with id '{job_id}'.");
        };
        let status = job["status"].as_str().unwrap_or("unknown");
        let mut tasks = self.tasks.lock();
        let Some(task) = tasks.remove(job_id) else {
            return format!("Job '{job_id}' already finished (status: {status}).");
        };
        if status != "running" || task.is_finished() {
            return format!("Job '{job_id}' already finished (status: {status}).");
        }
        if let Err(error) = self.jobs.cancel(job_id) {
            return format!("Error: {error}.");
        }
        task.abort();
        format!("Successfully cancelled job '{job_id}'.")
    }

    fn list(&self) -> String {
        let Ok(jobs) = self.jobs.list() else {
            return "Error: Unable to list subagent jobs.".into();
        };
        if jobs.is_empty() {
            return "No subagent jobs active or recorded.".into();
        }
        let rows = jobs
            .iter()
            .map(|job| {
                let id = job["job_id"].as_str().unwrap_or_default();
                let name = job["subagent_name"].as_str().unwrap_or("unknown");
                let status = job["status"].as_str().unwrap_or("unknown").to_uppercase();
                format!(
                    "- **{id}** [{name}]: {status} ({:.1}s)",
                    elapsed_seconds(job)
                )
            })
            .collect::<Vec<_>>();
        format!("### Subagent Jobs:\n{}", rows.join("\n"))
    }

    fn reconcile(&self, job_id: &str, outcome: &str, detail: &str) -> String {
        match self.jobs.reconcile(job_id, outcome, detail) {
            Ok(_) => format!("Recorded verified outcome '{outcome}' for job '{job_id}'."),
            Err(error) => format!("Error: {error}."),
        }
    }
}

fn elapsed_seconds(job: &Value) -> f64 {
    let start = job["started_at"].as_f64().unwrap_or_default();
    let end = job["completed_at"].as_f64().unwrap_or_else(now_seconds);
    (end - start).max(0.0)
}

fn now_seconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or_default()
}

#[derive(Clone, Copy)]
enum FleetToolKind {
    Launch,
    Check,
    Update,
    Cancel,
    List,
    Reconcile,
}

struct FleetTool {
    fleet: Arc<AsyncDelegationFleet>,
    kind: FleetToolKind,
}

impl FleetTool {
    fn name(&self) -> &'static str {
        match self.kind {
            FleetToolKind::Launch => "launch_subagent",
            FleetToolKind::Check => "check_subagent",
            FleetToolKind::Update => "update_subagent",
            FleetToolKind::Cancel => "cancel_subagent",
            FleetToolKind::List => "list_subagents",
            FleetToolKind::Reconcile => "reconcile_subagent",
        }
    }

    fn description(&self) -> &'static str {
        match self.kind {
            FleetToolKind::Launch => "Launch a subagent asynchronously in the background. Returns a job_id immediately.",
            FleetToolKind::Check => "Check the execution status and output of a background subagent by job_id.",
            FleetToolKind::Update => "Append guidance to the durable job record. This does not inject instructions into an already running callback.",
            FleetToolKind::Cancel => "Cancel a running background subagent task.",
            FleetToolKind::List => "List all background subagent jobs and their statuses.",
            FleetToolKind::Reconcile => "Record an externally verified outcome for a job interrupted by process restart.",
        }
    }

    fn schema(&self) -> Value {
        match self.kind {
            FleetToolKind::Launch => {
                json!({"type":"object","properties":{"subagent_name":{"type":"string"},"prompt":{"type":"string"}},"required":["subagent_name","prompt"]})
            }
            FleetToolKind::Check | FleetToolKind::Cancel => {
                json!({"type":"object","properties":{"job_id":{"type":"string"}},"required":["job_id"]})
            }
            FleetToolKind::Update => {
                json!({"type":"object","properties":{"job_id":{"type":"string"},"message":{"type":"string"}},"required":["job_id","message"]})
            }
            FleetToolKind::List => json!({"type":"object","properties":{}}),
            FleetToolKind::Reconcile => {
                json!({"type":"object","properties":{"job_id":{"type":"string"},"outcome":{"type":"string","enum":["completed","failed","cancelled"]},"detail":{"type":"string"}},"required":["job_id","outcome","detail"]})
            }
        }
    }
}

#[async_trait]
impl ToolBackend for FleetTool {
    fn name(&self) -> &str {
        self.name()
    }

    fn description(&self) -> &str {
        self.description()
    }

    fn schema_json(&self) -> Option<Value> {
        Some(self.schema())
    }

    async fn call(&self, arguments: Value) -> Result<String, String> {
        let string = |name: &str| {
            arguments
                .get(name)
                .and_then(Value::as_str)
                .unwrap_or_default()
        };
        Ok(match self.kind {
            FleetToolKind::Launch => self.fleet.launch(string("subagent_name"), string("prompt")),
            FleetToolKind::Check => self.fleet.describe(string("job_id")),
            FleetToolKind::Update => self.fleet.update(string("job_id"), string("message")),
            FleetToolKind::Cancel => self.fleet.cancel(string("job_id")),
            FleetToolKind::List => self.fleet.list(),
            FleetToolKind::Reconcile => {
                self.fleet
                    .reconcile(string("job_id"), string("outcome"), string("detail"))
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::AsyncDelegationFleet;
    use crate::types::ModelResponse;
    use crate::{models::MockModel, Agent};
    use std::sync::Arc;

    fn response(content: &str) -> ModelResponse {
        ModelResponse {
            content: Some(content.to_string()),
            tool_calls: Vec::new(),
            prompt_tokens: 2,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: 1,
            reasoning_tokens: 0,
            total_tokens: 3,
            latency_ms: 0.0,
            provider: Some("mock".into()),
            model: Some("mock".into()),
            estimated_cost_usd: None,
            cost_rate_provenance: None,
        }
    }

    #[tokio::test]
    async fn fleet_exposes_shared_tool_contract_and_completes_child_run() {
        let fleet = Arc::new(AsyncDelegationFleet::new(None).unwrap());
        let child = Arc::new(
            Agent::builder(Arc::new(MockModel::new(vec![response(
                "Invoice reviewed.",
            )])))
            .name("reviewer")
            .build()
            .unwrap(),
        );
        fleet.register_subagent(child).unwrap();

        let tools = fleet.tools();
        let names = tools.iter().map(|tool| tool.name()).collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "launch_subagent",
                "check_subagent",
                "update_subagent",
                "cancel_subagent",
                "list_subagents",
                "reconcile_subagent"
            ]
        );
        let parent = Agent::builder(Arc::new(MockModel::new(Vec::new())))
            .name("coordinator")
            .async_subagents(fleet.clone())
            .build()
            .unwrap();
        for tool in [
            "launch_subagent",
            "check_subagent",
            "update_subagent",
            "cancel_subagent",
            "list_subagents",
            "reconcile_subagent",
        ] {
            assert!(parent.runner().tools.contains_key(tool), "missing {tool}");
        }
        let launch = tools
            .iter()
            .find(|tool| tool.name() == "launch_subagent")
            .unwrap();
        let result = launch
            .call(serde_json::json!({"subagent_name":"reviewer","prompt":"Review invoice."}))
            .await
            .unwrap();
        let job_id = result
            .split("job_id: '")
            .nth(1)
            .unwrap()
            .trim_end_matches("'.");

        for _ in 0..100 {
            if fleet
                .jobs
                .get(job_id)
                .unwrap()
                .and_then(|job| {
                    job.get("status")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                })
                .as_deref()
                == Some("completed")
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let result = fleet.describe(job_id);
        assert!(result.contains("COMPLETED"), "{result}");
        assert!(result.contains("Invoice reviewed."), "{result}");
        for _ in 0..100 {
            if fleet.tasks.lock().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert!(
            fleet.tasks.lock().is_empty(),
            "completed JoinHandle retained"
        );
        fleet.close().await;
    }

    #[tokio::test]
    async fn an_ended_job_keeps_its_numbers_alone() {
        let fleet = Arc::new(AsyncDelegationFleet::new(None).unwrap());
        let child = Agent::builder(Arc::new(MockModel::new(vec![
            response("one"),
            response("two"),
            response("three"),
        ])))
        .name("worker")
        .build()
        .unwrap();
        fleet.register_subagent(Arc::new(child)).unwrap();
        let ids: Vec<String> = (0..3)
            .map(|_| {
                let told = fleet.launch("worker", "go");
                let id = told.split("job_id: '").nth(1).unwrap();
                id.trim_end_matches("'.").to_string()
            })
            .collect();
        let running = || {
            let usages = fleet.usages.lock();
            let running = usages.values();
            running
                .filter(|kept| matches!(kept, super::Kept::Running(_)))
                .count()
        };
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            while running() > 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("a job that has ended still holds its scope");
        for id in &ids {
            let total = fleet.job_usage(id).expect("its numbers are kept").total;
            assert_eq!((total.prompt_tokens, total.completion_tokens), (2, 1));
        }
    }

    #[tokio::test]
    async fn fleet_reaps_many_immediate_completion_handles_without_spawn_insert_race() {
        let fleet = Arc::new(AsyncDelegationFleet::new(None).unwrap());
        for index in 0..12 {
            let child = Arc::new(
                Agent::builder(Arc::new(MockModel::new(vec![response("done")])))
                    .name(format!("worker-{index}"))
                    .build()
                    .unwrap(),
            );
            fleet.register_subagent(child).unwrap();
        }
        let launch = fleet
            .tools()
            .into_iter()
            .find(|tool| tool.name() == "launch_subagent")
            .unwrap();

        let mut job_ids = Vec::new();
        for index in 0..12 {
            let result = launch
                .call(serde_json::json!({
                    "subagent_name": format!("worker-{index}"),
                    "prompt": "complete immediately"
                }))
                .await
                .unwrap();
            job_ids.push(
                result
                    .split("job_id: '")
                    .nth(1)
                    .unwrap()
                    .trim_end_matches("'.")
                    .to_string(),
            );
        }

        for _ in 0..500 {
            let all_completed = job_ids.iter().all(|id| {
                fleet
                    .jobs
                    .get(id)
                    .ok()
                    .flatten()
                    .and_then(|job| {
                        job.get("status")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned)
                    })
                    .as_deref()
                    == Some("completed")
            });
            if all_completed && fleet.tasks.lock().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        assert!(job_ids.iter().all(|id| {
            fleet
                .jobs
                .get(id)
                .ok()
                .flatten()
                .and_then(|job| {
                    job.get("status")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                })
                .as_deref()
                == Some("completed")
        }));
        assert!(fleet.tasks.lock().is_empty());
        fleet.close().await;
    }
}

#[cfg(test)]
mod usage_tests {
    use super::AsyncDelegationFleet;
    use crate::runner::turn_loop::usage_test_support::{call, dollar_rates, response, Script};
    use crate::{Agent, CoreRunner, RunnerConfig, ToolBackend};
    use serde_json::{json, Value};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Notify;

    /// The job's tool: says it was reached, then waits until it is let through.
    struct Gate {
        reached: Arc<Notify>,
        open: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl ToolBackend for Gate {
        fn name(&self) -> &str {
            "gate"
        }
        fn description(&self) -> &str {
            "waits"
        }
        fn schema_json(&self) -> Option<Value> {
            Some(json!({"type":"object","properties":{}}))
        }
        async fn call(&self, _arguments: Value) -> Result<String, String> {
            self.reached.notify_one();
            self.open.notified().await;
            Ok("through".into())
        }
    }

    /// The parent's tool: returns once the job's first model call has been made.
    struct WaitForJob(Arc<Notify>);

    #[async_trait::async_trait]
    impl ToolBackend for WaitForJob {
        fn name(&self) -> &str {
            "wait_for_job"
        }
        fn description(&self) -> &str {
            "waits for the job"
        }
        fn schema_json(&self) -> Option<Value> {
            Some(json!({"type":"object","properties":{}}))
        }
        async fn call(&self, _arguments: Value) -> Result<String, String> {
            tokio::time::timeout(Duration::from_secs(10), self.0.notified())
                .await
                .map_err(|_| "the job never reached its tool".to_string())?;
            Ok("the job is running".into())
        }
    }

    /// The parent's tool: returns once every job has ended.
    struct WaitForEnd(Arc<AsyncDelegationFleet>);

    #[async_trait::async_trait]
    impl ToolBackend for WaitForEnd {
        fn name(&self) -> &str {
            "wait_for_end"
        }
        fn description(&self) -> &str {
            "waits for every job to end"
        }
        fn schema_json(&self) -> Option<Value> {
            Some(json!({"type":"object","properties":{}}))
        }
        async fn call(&self, _arguments: Value) -> Result<String, String> {
            for _ in 0..2_000 {
                let jobs = self.0.jobs.list().unwrap();
                if !jobs.is_empty()
                    && jobs
                        .iter()
                        .all(|job| job["status"].as_str() != Some("running"))
                {
                    return Ok("ended".into());
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Err("the jobs never ended".into())
        }
    }

    fn launch() -> crate::types::ToolCall {
        call(
            "p1",
            "launch_subagent",
            json!({"subagent_name": "worker", "prompt": "work"}),
        )
    }

    fn parent(
        script: &Arc<Script>,
        fleet: &Arc<AsyncDelegationFleet>,
        extra: Arc<dyn ToolBackend>,
        config: RunnerConfig,
    ) -> CoreRunner {
        let mut tools = fleet.tools();
        tools.push(extra);
        CoreRunner::with_config(
            script.clone(),
            tools,
            20,
            crate::barrier::ArtifactBarrierConfig::default(),
            config,
        )
    }

    async fn wait_until_ended(fleet: &AsyncDelegationFleet, job_id: &str) {
        for _ in 0..2_000 {
            if fleet.jobs.get(job_id).unwrap().unwrap()["status"].as_str() != Some("running") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("job {job_id} never ended");
    }

    /// The job's first call (200 + 20 tokens) is made while the parent runs; the parent returns,
    /// then the job's second call (300 + 30) is made.
    async fn job_that_outlives_its_parent() -> (
        Arc<AsyncDelegationFleet>,
        crate::types::AgentResult,
        Arc<Notify>,
    ) {
        let fleet = Arc::new(AsyncDelegationFleet::new(None).unwrap());
        let reached = Arc::new(Notify::new());
        let open = Arc::new(Notify::new());
        let job_script = Arc::new(Script::new(vec![
            Ok(response(
                None,
                vec![call("g1", "gate", json!({}))],
                200,
                20,
                2,
            )),
            Ok(response(Some("job done"), Vec::new(), 300, 30, 3)),
        ]));
        let worker = Agent::builder(job_script)
            .config(dollar_rates())
            .name("worker")
            .tool(Arc::new(Gate {
                reached: Arc::clone(&reached),
                open: Arc::clone(&open),
            }))
            .build()
            .unwrap();
        fleet.register_subagent(Arc::new(worker)).unwrap();
        let parent_script = Arc::new(Script::new(vec![
            Ok(response(None, vec![launch()], 100, 10, 1)),
            Ok(response(
                None,
                vec![call("p2", "wait_for_job", json!({}))],
                100,
                10,
                1,
            )),
            Ok(response(Some("parent done"), Vec::new(), 100, 10, 1)),
        ]));
        let result = parent(
            &parent_script,
            &fleet,
            Arc::new(WaitForJob(reached)),
            dollar_rates(),
        )
        .run("parent".into(), None, "go".into())
        .await
        .unwrap();
        (fleet, result, open)
    }

    #[tokio::test]
    async fn a_background_jobs_usage_before_its_parent_returns_is_in_the_parents_totals() {
        let (fleet, result, open) = job_that_outlives_its_parent().await;
        assert_eq!(result.content, "parent done");
        // the parent's three calls and the job's first
        assert_eq!(result.prompt_tokens, 300 + 200);
        assert_eq!(result.completion_tokens, 30 + 20);
        assert_eq!(result.reasoning_tokens, 3 + 2);
        assert_eq!(result.total_cost_usd, (500 + 2 * 50) as f64);
        assert_eq!(result.model_usages.len(), 3, "the parent's own calls");
        open.notify_one();
        let job_id = fleet.jobs.list().unwrap()[0]["job_id"]
            .as_str()
            .unwrap()
            .to_string();
        wait_until_ended(&fleet, &job_id).await;
        assert_eq!(
            fleet.jobs.get(&job_id).unwrap().unwrap()["result"],
            json!("job done")
        );
        fleet.close().await;
    }

    #[tokio::test]
    async fn a_background_job_reports_all_its_usage_and_the_part_its_parent_counted() {
        let (fleet, result, open) = job_that_outlives_its_parent().await;
        let job_id = fleet.jobs.list().unwrap()[0]["job_id"]
            .as_str()
            .unwrap()
            .to_string();
        let running = fleet.job_usage(&job_id).unwrap();
        assert_eq!(running.total.prompt_tokens, 200);
        assert_eq!(running.in_launching_run.prompt_tokens, 200);
        open.notify_one();
        wait_until_ended(&fleet, &job_id).await;
        let usage = fleet.job_usage(&job_id).unwrap();
        assert_eq!(usage.total.prompt_tokens, 500);
        assert_eq!(usage.total.completion_tokens, 50);
        assert_eq!(usage.total.reasoning_tokens, 5);
        assert_eq!(usage.total.total_tokens, 550);
        assert_eq!(usage.total.cost_usd, (500 + 2 * 50) as f64);
        assert!(usage.total.cost_estimate_complete);
        assert_eq!(usage.in_launching_run.prompt_tokens, 200);
        assert_eq!(usage.in_launching_run.completion_tokens, 20);
        assert_eq!(usage.in_launching_run.cost_usd, (200 + 2 * 20) as f64);
        // nothing is counted twice: the parent has its own calls and the part it counted
        assert_eq!(
            result.prompt_tokens,
            300 + usage.in_launching_run.prompt_tokens
        );
        assert!(fleet.job_usage("job_unknown").is_none());
        fleet.close().await;
    }

    #[tokio::test]
    async fn a_jobs_unpriced_call_keeps_its_tokens_in_the_totals() {
        // The worker has a cost cap of its own and a reply with cache tokens its rates cannot
        // price: the worker fails, and the parent (no cap) keeps going. The call was billed: its
        // tokens are in both runs' totals, with the cost marked incomplete.
        let fleet = Arc::new(AsyncDelegationFleet::new(None).unwrap());
        let mut unpriced = response(Some("job done"), Vec::new(), 200, 20, 2);
        unpriced.cached_prompt_tokens = 50;
        let job_script = Arc::new(Script::new(vec![Ok(unpriced)]));
        let worker = Agent::builder(job_script)
            .config(RunnerConfig {
                max_cost_usd: Some(1_000_000.0),
                cost_rate_provenance: Some(crate::types::CostRateProvenance {
                    source: "test-rate-card".into(),
                    revision: "v1".into(),
                    expires_at_unix: 4_000_000_000.0,
                }),
                ..dollar_rates()
            })
            .name("worker")
            .build()
            .unwrap();
        fleet.register_subagent(Arc::new(worker)).unwrap();
        let parent_script = Arc::new(Script::new(vec![
            Ok(response(None, vec![launch()], 100, 10, 1)),
            Ok(response(
                None,
                vec![call("p2", "wait_for_end", json!({}))],
                100,
                10,
                1,
            )),
            Ok(response(Some("parent done"), Vec::new(), 100, 10, 1)),
        ]));
        let result = parent(
            &parent_script,
            &fleet,
            Arc::new(WaitForEnd(Arc::clone(&fleet))),
            dollar_rates(),
        )
        .run("parent".into(), None, "go".into())
        .await
        .unwrap();
        assert_eq!(result.content, "parent done");
        assert_eq!(result.prompt_tokens, 300 + 200);
        assert_eq!(result.completion_tokens, 30 + 20);
        assert!(!result.cost_estimate_complete);
        let job = &fleet.jobs.list().unwrap()[0];
        assert_eq!(job["status"], json!("failed"));
        let usage = fleet.job_usage(job["job_id"].as_str().unwrap()).unwrap();
        assert_eq!(usage.total.prompt_tokens, 200);
        assert!(!usage.total.cost_estimate_complete);
        fleet.close().await;
    }

    #[tokio::test]
    async fn a_background_job_is_held_to_its_parents_cost_guardrail() {
        // The parent has a cost cap; the worker's own configuration has none and no rate
        // provenance. Its call spends from the parent's budget, so it needs one, as the
        // parent's own call would, and the parent fails with the same error.
        let fleet = Arc::new(AsyncDelegationFleet::new(None).unwrap());
        let job_script = Arc::new(Script::new(vec![Ok(response(
            Some("job done"),
            Vec::new(),
            200,
            20,
            2,
        ))]));
        let worker = Agent::builder(job_script)
            .config(dollar_rates())
            .name("worker")
            .build()
            .unwrap();
        fleet.register_subagent(Arc::new(worker)).unwrap();
        let parent_script = Arc::new(Script::new(vec![
            Ok(response(None, vec![launch()], 100, 10, 1)),
            Ok(response(
                None,
                vec![call("p2", "wait_for_end", json!({}))],
                100,
                10,
                1,
            )),
            Ok(response(Some("parent done"), Vec::new(), 100, 10, 1)),
        ]));
        let config = RunnerConfig {
            max_cost_usd: Some(1_000_000.0),
            cost_rate_provenance: Some(crate::types::CostRateProvenance {
                source: "test-rate-card".into(),
                revision: "v1".into(),
                expires_at_unix: 4_000_000_000.0,
            }),
            ..dollar_rates()
        };
        let error = parent(
            &parent_script,
            &fleet,
            Arc::new(WaitForEnd(Arc::clone(&fleet))),
            config,
        )
        .run("parent".into(), None, "go".into())
        .await
        .unwrap_err();
        assert!(error.contains("cost budget requires provenance"), "{error}");
        let job = &fleet.jobs.list().unwrap()[0];
        assert_eq!(job["status"], json!("failed"));
        fleet.close().await;
    }

    /// The job's tool: records the delegation state of the run that calls it.
    struct Position(tokio::sync::mpsc::UnboundedSender<Option<crate::subagents::DelegationState>>);

    #[async_trait::async_trait]
    impl ToolBackend for Position {
        fn name(&self) -> &str {
            "position"
        }
        fn description(&self) -> &str {
            "records the run's place in the delegation chain"
        }
        fn schema_json(&self) -> Option<Value> {
            Some(json!({"type":"object","properties":{}}))
        }
        async fn call(&self, _arguments: Value) -> Result<String, String> {
            let _ = self.0.send(crate::subagents::current_delegation());
            Ok("recorded".into())
        }
    }

    fn limited(name: &str, max_depth: i64) -> RunnerConfig {
        RunnerConfig {
            agent_name: name.into(),
            delegation: Some(crate::subagents::DelegationState::root(name, max_depth)),
            ..dollar_rates()
        }
    }

    async fn launch_from(config: RunnerConfig, fleet: &Arc<AsyncDelegationFleet>) -> String {
        let script = Arc::new(Script::new(vec![
            Ok(response(None, vec![launch()], 1, 1, 0)),
            Ok(response(Some("done"), Vec::new(), 1, 1, 0)),
        ]));
        let runner = CoreRunner::with_config(
            script,
            fleet.tools(),
            20,
            crate::barrier::ArtifactBarrierConfig::default(),
            config,
        );
        let result = runner.run("lead".into(), None, "go".into()).await.unwrap();
        let answer = result.history.iter().find(|m| m.role == "tool").unwrap();
        crate::types::parts_text(&answer.content)
    }

    #[tokio::test]
    async fn a_background_job_runs_one_level_below_the_run_that_launched_it() {
        let (seen, mut positions) = tokio::sync::mpsc::unbounded_channel();
        let worker = Agent::builder(Arc::new(Script::new(vec![
            Ok(response(
                None,
                vec![call("c1", "position", json!({}))],
                1,
                1,
                0,
            )),
            Ok(response(Some("job done"), Vec::new(), 1, 1, 0)),
        ])))
        .name("worker")
        .tool(Arc::new(Position(seen)))
        .build()
        .unwrap();
        let fleet = Arc::new(AsyncDelegationFleet::new(None).unwrap());
        fleet.register_subagent(Arc::new(worker)).unwrap();
        launch_from(limited("lead", 2), &fleet).await;
        let position = tokio::time::timeout(Duration::from_secs(10), positions.recv())
            .await
            .expect("the job reaches its tool")
            .unwrap()
            .expect("a job's tool call belongs to a run");
        assert_eq!(position.depth, 2);
        assert_eq!(position.max_depth, 2);
        assert_eq!(position.chain, ["lead", "worker"]);
        fleet.close().await;
    }

    #[tokio::test]
    async fn a_task_child_has_its_own_place_and_depth_limit() {
        let (seen, mut positions) = tokio::sync::mpsc::unbounded_channel();
        let script = Arc::new(Script::new(vec![
            Ok(response(
                None,
                vec![call(
                    "p1",
                    "task",
                    json!({"subagent_name": "worker", "prompt": "work"}),
                )],
                1,
                1,
                0,
            )),
            Ok(response(
                None,
                vec![call("c1", "position", json!({}))],
                1,
                1,
                0,
            )),
            Ok(response(Some("child done"), Vec::new(), 1, 1, 0)),
            Ok(response(Some("done"), Vec::new(), 1, 1, 0)),
        ]));
        let model: Arc<dyn crate::ModelBackend> = script;
        let position: Arc<dyn ToolBackend> = Arc::new(Position(seen));
        let config = limited("lead", 3);
        let task = crate::subagents::build_dispatch_tool(
            &json!([{"name": "worker", "instructions": "work", "max_depth": 7}]),
            &model,
            &[Arc::clone(&position)],
            &config,
            0,
            Vec::new(),
            3,
            false,
            0,
        )
        .unwrap()
        .unwrap();
        CoreRunner::with_config(
            model,
            vec![position, task],
            20,
            crate::barrier::ArtifactBarrierConfig::default(),
            config,
        )
        .run("lead".into(), None, "go".into())
        .await
        .unwrap();
        let position = positions.try_recv().unwrap().unwrap();
        assert_eq!((position.depth, position.max_depth), (2, 7));
        assert_eq!(position.chain, ["lead", "worker"]);
    }

    #[tokio::test]
    async fn a_background_job_is_held_to_the_depth_and_cycle_limits() {
        let worker = Agent::builder(Arc::new(Script::new(Vec::new())))
            .name("worker")
            .build()
            .unwrap();
        let fleet = Arc::new(AsyncDelegationFleet::new(None).unwrap());
        fleet.register_subagent(Arc::new(worker)).unwrap();
        assert_eq!(
            launch_from(limited("lead", 1), &fleet).await,
            "Error: Subagent recursion depth 2 exceeded max_depth=1. Delegation chain: lead -> worker"
        );
        assert_eq!(
            launch_from(limited("worker", 3), &fleet).await,
            "Error: Circular subagent delegation detected: worker"
        );
        assert!(fleet.jobs.list().unwrap().is_empty());
        fleet.close().await;
    }

    /// The job's tool: records the owner its shell calls would give their jobs, and what masks their files.
    use ish_caps::jobs::JobOwner;

    #[allow(clippy::type_complexity)]
    struct Owner(Arc<parking_lot::Mutex<Option<(Option<JobOwner>, Option<String>)>>>);

    #[async_trait::async_trait]
    impl ToolBackend for Owner {
        fn name(&self) -> &str {
            "owner"
        }
        fn description(&self) -> &str {
            "records the job owner"
        }
        fn schema_json(&self) -> Option<Value> {
            Some(json!({"type":"object","properties":{}}))
        }
        async fn call(&self, _arguments: Value) -> Result<String, String> {
            let masker = ish_caps::jobs::current_run_masker();
            *self.0.lock() = Some((
                ish_caps::jobs::current_job_owner(),
                masker.map(|masker| masker.mask_in_place("a given-secret")),
            ));
            Ok("recorded".into())
        }
    }

    /// A background subagent's shell calls start jobs owned by the launching run's owner (its session), so the
    /// session lists them and ends them at its close, and confined as the session's; what they leave in files is
    /// masked as that run masks.
    #[tokio::test]
    async fn a_background_jobs_shell_calls_keep_the_launching_runs_job_owner() {
        let fleet = Arc::new(AsyncDelegationFleet::new(None).unwrap());
        let seen = Arc::new(parking_lot::Mutex::new(None));
        let job_script = Arc::new(Script::new(vec![
            Ok(response(
                None,
                vec![call("o1", "owner", json!({}))],
                1,
                1,
                0,
            )),
            Ok(response(Some("job done"), Vec::new(), 1, 1, 0)),
        ]));
        let worker = Agent::builder(job_script)
            .config(dollar_rates())
            .name("worker")
            .tool(Arc::new(Owner(Arc::clone(&seen))))
            .build()
            .unwrap();
        fleet.register_subagent(Arc::new(worker)).unwrap();
        let parent_script = Arc::new(Script::new(vec![
            Ok(response(None, vec![launch()], 1, 1, 0)),
            Ok(response(
                None,
                vec![call("p2", "wait_for_end", json!({}))],
                1,
                1,
                0,
            )),
            Ok(response(Some("parent done"), Vec::new(), 1, 1, 0)),
        ]));
        let runner = parent(
            &parent_script,
            &fleet,
            Arc::new(WaitForEnd(Arc::clone(&fleet))),
            crate::RunnerConfig {
                secret_masker: Some(ish_data_plane::masking::SecretMasker::new(vec![
                    "given-secret".into(),
                ])),
                ..dollar_rates()
            },
        );
        let sandbox = ish_caps::confine::SessionSandbox::new(
            ish_data_plane::events::SandboxMode::Workspace,
            Vec::new(),
            true,
        );
        let owner = JobOwner {
            id: "session-1".into(),
            sandbox: Some(Arc::new(sandbox)),
            call: Vec::new(),
        };
        let result = ish_caps::jobs::with_job_owner(
            Some(owner.clone()),
            runner.run("parent".into(), None, "go".into()),
        )
        .await
        .unwrap();
        assert_eq!(result.content, "parent done");
        let (had, masked) = seen.lock().clone().expect("a call");
        let had = had.expect("an owner");
        assert_eq!(had.id, "session-1");
        // The job's agent has no masker of its own.
        assert_eq!(masked.as_deref(), Some("a ************"));
        // The session's own, so a later change holds for the job's next command too.
        let (had, given) = (had.sandbox.expect("a sandbox"), owner.sandbox.unwrap());
        assert!(Arc::ptr_eq(&had, &given));
        fleet.close().await;
    }

    /// Refuses every tool that is not read-only.
    struct ReadOnly;

    impl crate::access::ToolAccess for ReadOnly {
        fn refusal(&self, tool: &Arc<dyn ToolBackend>) -> Option<String> {
            (!crate::access::reads_only(tool.as_ref())).then(|| "refused".to_string())
        }
    }

    /// A background subagent runs on its own task: what the launching turn may use binds it too.
    #[tokio::test]
    async fn a_background_job_keeps_the_access_policy_of_the_task_that_launched_it() {
        let fleet = Arc::new(AsyncDelegationFleet::new(None).unwrap());
        let seen = Arc::new(parking_lot::Mutex::new(None));
        let job_script = Arc::new(Script::new(vec![
            Ok(response(
                None,
                vec![call("o1", "owner", json!({}))],
                1,
                1,
                0,
            )),
            Ok(response(Some("job done"), Vec::new(), 1, 1, 0)),
        ]));
        let worker = Agent::builder(job_script)
            .config(dollar_rates())
            .name("worker")
            .tool(Arc::new(Owner(Arc::clone(&seen))))
            .build()
            .unwrap();
        fleet.register_subagent(Arc::new(worker)).unwrap();
        crate::access::within(Some(Arc::new(ReadOnly)), async {
            fleet.launch("worker", "go")
        })
        .await;
        WaitForEnd(Arc::clone(&fleet))
            .call(json!({}))
            .await
            .unwrap();
        assert_eq!(fleet.jobs.list().unwrap()[0]["status"], "completed");
        assert!(seen.lock().is_none(), "the job's tool ran");
        fleet.close().await;
    }
}
