//! Rust-native asynchronous subagent delegation tools.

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
pub struct AsyncDelegationFleet {
    agents: RwLock<HashMap<String, Arc<Agent>>>,
    jobs: AsyncJobStore,
    tasks: Arc<Mutex<HashMap<String, JoinHandle<()>>>>,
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

    fn launch(&self, subagent_name: &str, prompt: &str) -> String {
        let Some(agent) = self.agents.read().get(subagent_name).cloned() else {
            let mut available = self.agents.read().keys().cloned().collect::<Vec<_>>();
            available.sort();
            return format!(
                "Error: Unknown subagent '{subagent_name}'. Available: {}",
                available.join(", ")
            );
        };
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
        let mut task_map = self.tasks.lock();
        let task = tokio::spawn(async move {
            match agent
                .run_with_trace_id(format!("async-subagent-{task_job_id}"), task_prompt)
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
        });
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
