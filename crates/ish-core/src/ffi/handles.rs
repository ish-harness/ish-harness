use crate::context::{ContextStore, DocumentIndex};
use crate::data_plane::{BlobTable, ObjectTable};
use crate::events::{BoundedMailbox, EventBus, SqliteMailbox};
use crate::interceptors::{CycleDetector, GuardrailChecker, MetricsAccumulator};
use crate::mcp::transports::NativeMcpClient;
use crate::memory::{AgentsMdMemory, MemoryStore};
use crate::permissions::{NativeDataPlanePolicy, PermissionsManager, SecretMasker};
use crate::persistence::SqliteWalLogger;
use crate::protocols::{A2AMessageLog, AsyncJobStore};
use crate::runner::PlanState;
use crate::sandbox::LocalSandbox;
use crate::search::{Bm25Index, LwwScratchpad};
use crate::skills::SkillCatalog;
use dashmap::DashMap;
use parking_lot::Mutex as ParkingMutex;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

pub const MAX_OTEL_EXPORTS_IN_FLIGHT: usize = 16;

pub struct OTelExporter {
    pub endpoint: String,
    pub headers: serde_json::Map<String, serde_json::Value>,
    pub service_name: String,
    pub mode: String,
    pub export_to_memory: bool,
    pub disabled: bool,
    pub genai: bool,
    pub preset: Option<String>,
    /// Seconds one export may take.
    pub export_timeout: f64,
    pub client: reqwest::Client,
    pub spans: Vec<serde_json::Value>,
    pub in_flight: Arc<Semaphore>,
    pub cancellation: CancellationToken,
}

#[derive(Default)]
pub(crate) struct EventFailureBuffer {
    pub capacity: usize,
    pub rows: VecDeque<serde_json::Value>,
}

pub type EventSubscription = (
    String,
    u64,
    Arc<ParkingMutex<tokio::sync::broadcast::Receiver<String>>>,
);

#[derive(Clone)]
pub struct DurableStateBinding {
    pub persistence: SqliteWalLogger,
    pub namespace: String,
    pub(crate) lock: Arc<ParkingMutex<()>>,
}

/// Rust-owned evaluation run scheduling and aggregation state. SDKs only execute
/// host callbacks for assignments issued by this state machine.
pub(crate) struct EvalRunState {
    pub cases: Vec<serde_json::Value>,
    pub concurrency: usize,
    pub next_index: usize,
    pub assignments: HashMap<String, usize>,
    pub captures: Vec<Option<serde_json::Value>>,
    pub capture_artifact: bool,
    pub capture_inputs: bool,
    pub persistence_handle: Option<String>,
    pub run_id: Option<String>,
    pub terminal: bool,
    pub finalizing: bool,
    pub created_at: Instant,
}

/// A claimed approval-resume session held in Rust: the engine session plus the persistence logger it was
/// claimed on. Revision, claim token and snapshot are threaded here, so hosts never carry them between calls.
pub(crate) struct ApprovalSessionState {
    pub session: crate::engine::approval_resume::ApprovalResumeSession,
    pub logger: SqliteWalLogger,
    pub finished: bool,
}

/// Process-wide storage for opaque handles exposed by the C ABI.
pub struct UniversalHandleRegistry {
    pub sandboxes: DashMap<String, LocalSandbox>,
    /// How `sandbox.execute` runs commands of a sandbox (the `sandbox.create` options).
    pub(crate) sandbox_execution: DashMap<String, super::sandbox_fs::SandboxExecution>,
    pub object_tables: DashMap<String, ObjectTable>,
    pub blob_tables: DashMap<String, BlobTable>,
    pub event_buses: DashMap<String, EventBus>,
    pub(crate) event_failures: DashMap<String, Arc<ParkingMutex<EventFailureBuffer>>>,
    pub event_subscriptions: DashMap<String, EventSubscription>,
    pub mailboxes: DashMap<String, BoundedMailbox>,
    pub durable_mailboxes: DashMap<String, SqliteMailbox>,
    pub permissions: DashMap<String, PermissionsManager>,
    pub data_plane_policies: DashMap<String, NativeDataPlanePolicy>,
    /// Host callbacks a handle keeps (`ish_ffi_host_callback_open`), by (owner handle, handler name).
    /// Closing the owner drops them; each runs its close callback once its last call returned.
    pub(crate) host_callbacks:
        DashMap<(String, String), Arc<super::host_ops::RegisteredHostCallback>>,
    pub maskers: DashMap<String, SecretMasker>,
    pub persistence: DashMap<String, SqliteWalLogger>,
    pub(crate) approval_sessions: DashMap<String, Arc<ParkingMutex<ApprovalSessionState>>>,
    pub(crate) durable_state_locks: DashMap<String, Arc<ParkingMutex<()>>>,
    pub workflow_stores: DashMap<String, Arc<dyn crate::workflows::DurableStepStore>>,
    pub(crate) workflow_positions:
        DashMap<String, crate::workflows::sequence::WorkflowStepPositions>,
    /// MCP servers and their catalogs (`mcp.server.create`).
    pub(crate) mcp_servers: DashMap<String, super::mcp::McpServerCatalog>,
    /// Workflow graphs being built (`workflow.graph.create`).
    pub(crate) workflow_graphs: DashMap<String, super::workflow_graph::GraphDraft>,
    /// Runner register scopes (`runner.registers.*`).
    pub(crate) runner_registers: DashMap<String, super::runner_registers::RunnerRegisters>,
    pub contexts: DashMap<String, ContextStore>,
    pub(crate) document_indexes: DashMap<String, DocumentIndex>,
    pub context_persistence: DashMap<String, DurableStateBinding>,
    /// Storage directory given to `context.create`; storage-backed context operations use it when
    /// their request carries no `storage_dir`.
    pub(crate) context_storage_dirs: DashMap<String, String>,
    /// Context handles created with `blackboard_only`: their agent tools are the blackboard tool alone.
    pub(crate) context_blackboard_only: DashMap<String, ()>,
    pub memories: DashMap<String, MemoryStore>,
    pub memory_persistence: DashMap<String, DurableStateBinding>,
    pub bm25: DashMap<String, Bm25Index>,
    pub scratchpads: DashMap<String, LwwScratchpad>,
    pub skills: DashMap<String, SkillCatalog>,
    pub agents_md: DashMap<String, AgentsMdMemory>,
    pub plans: DashMap<String, PlanState>,
    pub cycle_detectors: DashMap<String, CycleDetector>,
    pub metrics: DashMap<String, MetricsAccumulator>,
    pub otel_exporters: DashMap<String, Arc<ParkingMutex<OTelExporter>>>,
    pub guardrails: DashMap<String, GuardrailChecker>,
    pub async_jobs: DashMap<String, AsyncJobStore>,
    /// Delegation fleets opened by `ish_ffi_async_jobs_open_fleet`; each owns its job threads.
    pub(crate) async_fleets: DashMap<String, Arc<super::async_fleet::AsyncFleet>>,
    pub a2a_logs: DashMap<String, A2AMessageLog>,
    pub(super) agui_streams: DashMap<String, Arc<super::agui::AguiStream>>,
    pub mcp_clients: DashMap<String, Arc<NativeMcpClient>>,
    /// Rust monotonic clocks held across host agent callbacks for evaluation.
    pub(crate) eval_timers: DashMap<String, Instant>,
    pub(crate) eval_runs: DashMap<String, Arc<ParkingMutex<EvalRunState>>>,
    pub(crate) eval_run_count: AtomicUsize,
}

impl Default for UniversalHandleRegistry {
    fn default() -> Self {
        Self {
            sandboxes: DashMap::new(),
            sandbox_execution: DashMap::new(),
            object_tables: DashMap::new(),
            blob_tables: DashMap::new(),
            event_buses: DashMap::new(),
            event_failures: DashMap::new(),
            event_subscriptions: DashMap::new(),
            mailboxes: DashMap::new(),
            durable_mailboxes: DashMap::new(),
            permissions: DashMap::new(),
            data_plane_policies: DashMap::new(),
            host_callbacks: DashMap::new(),
            maskers: DashMap::new(),
            persistence: DashMap::new(),
            approval_sessions: DashMap::new(),
            durable_state_locks: DashMap::new(),
            workflow_stores: DashMap::new(),
            workflow_positions: DashMap::new(),
            runner_registers: DashMap::new(),
            workflow_graphs: DashMap::new(),
            mcp_servers: DashMap::new(),
            contexts: DashMap::new(),
            document_indexes: DashMap::new(),
            context_persistence: DashMap::new(),
            context_storage_dirs: DashMap::new(),
            context_blackboard_only: DashMap::new(),
            memories: DashMap::new(),
            memory_persistence: DashMap::new(),
            bm25: DashMap::new(),
            scratchpads: DashMap::new(),
            skills: DashMap::new(),
            agents_md: DashMap::new(),
            plans: DashMap::new(),
            cycle_detectors: DashMap::new(),
            metrics: DashMap::new(),
            otel_exporters: DashMap::new(),
            guardrails: DashMap::new(),
            async_jobs: DashMap::new(),
            async_fleets: DashMap::new(),
            a2a_logs: DashMap::new(),
            agui_streams: DashMap::new(),
            mcp_clients: DashMap::new(),
            eval_timers: DashMap::new(),
            eval_runs: DashMap::new(),
            eval_run_count: AtomicUsize::new(0),
        }
    }
}

impl UniversalHandleRegistry {
    /// Register a reference to an existing Rust metrics accumulator.
    pub fn register_metrics(&self, metrics: MetricsAccumulator) -> String {
        let handle = super::next_handle("metrics");
        self.metrics.insert(handle.clone(), metrics);
        handle
    }
}

static GLOBAL_REGISTRY: OnceLock<UniversalHandleRegistry> = OnceLock::new();

pub fn global_registry() -> &'static UniversalHandleRegistry {
    GLOBAL_REGISTRY.get_or_init(UniversalHandleRegistry::default)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HandleKind {
    Sandbox,
    ObjectTable,
    BlobTable,
    EventBus,
    EventSubscription,
    Mailbox,
    Permissions,
    DataPlanePolicy,
    Masker,
    Persistence,
    ApprovalSession,
    WorkflowStore,
    WorkflowPositions,
    RunnerRegisters,
    WorkflowGraph,
    McpServer,
    Context,
    DocumentIndex,
    Memory,
    Bm25,
    Scratchpad,
    Skills,
    AgentsMd,
    Plan,
    CycleDetector,
    Metrics,
    OTelExporter,
    Guardrail,
    AsyncJobs,
    AsyncFleet,
    A2A,
    AguiStream,
    McpClient,
    EvalRun,
    AgentStream,
    ControlPlane,
    Session,
}

fn handle_kind(handle: &str) -> Option<HandleKind> {
    [
        ("sb_", HandleKind::Sandbox),
        ("obj_", HandleKind::ObjectTable),
        ("blob_", HandleKind::BlobTable),
        ("events_", HandleKind::EventBus),
        ("sub_", HandleKind::EventSubscription),
        ("mailbox_", HandleKind::Mailbox),
        ("perm_", HandleKind::Permissions),
        ("policy_", HandleKind::DataPlanePolicy),
        ("masker_", HandleKind::Masker),
        ("wal_", HandleKind::Persistence),
        ("approval_session_", HandleKind::ApprovalSession),
        ("workflow_store_", HandleKind::WorkflowStore),
        ("workflow_positions_", HandleKind::WorkflowPositions),
        ("runner_registers_", HandleKind::RunnerRegisters),
        ("workflow_graph_", HandleKind::WorkflowGraph),
        ("mcp_server_", HandleKind::McpServer),
        ("context_", HandleKind::Context),
        ("document_index_", HandleKind::DocumentIndex),
        ("mem_", HandleKind::Memory),
        ("bm25_", HandleKind::Bm25),
        ("scratch_", HandleKind::Scratchpad),
        ("skills_", HandleKind::Skills),
        ("agentsmd_", HandleKind::AgentsMd),
        ("plan_", HandleKind::Plan),
        ("cycle_", HandleKind::CycleDetector),
        ("metrics_", HandleKind::Metrics),
        ("otel_exporter_", HandleKind::OTelExporter),
        ("guardrail_", HandleKind::Guardrail),
        ("async_jobs_", HandleKind::AsyncJobs),
        ("async_fleet_", HandleKind::AsyncFleet),
        ("a2a_", HandleKind::A2A),
        ("agui_stream_", HandleKind::AguiStream),
        ("mcp_client_", HandleKind::McpClient),
        ("evalrun_", HandleKind::EvalRun),
        (super::stream::STREAM_HANDLE_PREFIX, HandleKind::AgentStream),
        (super::sessions::SESSION_PREFIX, HandleKind::Session),
        (super::sessions::EVENTS_PREFIX, HandleKind::Session),
        (super::sessions::HTTP_PREFIX, HandleKind::Session),
        (
            super::control_plane::HANDLE_PREFIX,
            HandleKind::ControlPlane,
        ),
    ]
    .into_iter()
    .find_map(|(prefix, kind)| handle.starts_with(prefix).then_some(kind))
}

pub(super) fn close_registered_handle(
    reg: &UniversalHandleRegistry,
    handle: &str,
) -> Result<bool, String> {
    let Some(kind) = handle_kind(handle) else {
        return Ok(false);
    };
    let closed = match kind {
        HandleKind::Sandbox => {
            reg.sandbox_execution.remove(handle);
            reg.sandboxes.remove(handle).is_some()
        }
        HandleKind::ObjectTable => reg.object_tables.remove(handle).is_some(),
        HandleKind::BlobTable => reg.blob_tables.remove(handle).is_some(),
        HandleKind::EventBus => {
            reg.event_failures.remove(handle);
            if let Some((_, bus)) = reg.event_buses.remove(handle) {
                let subscriptions = reg
                    .event_subscriptions
                    .iter()
                    .filter(|entry| entry.value().0 == handle)
                    .map(|entry| entry.key().clone())
                    .collect::<Vec<_>>();
                for subscription in subscriptions {
                    if let Some((_, (_, subscriber_id, _))) =
                        reg.event_subscriptions.remove(&subscription)
                    {
                        bus.unsubscribe(subscriber_id);
                    }
                }
                true
            } else {
                false
            }
        }
        HandleKind::EventSubscription => {
            if let Some((_, (bus_handle, subscriber_id, _))) =
                reg.event_subscriptions.remove(handle)
            {
                if let Some(bus) = reg.event_buses.get(&bus_handle) {
                    bus.unsubscribe(subscriber_id);
                }
                true
            } else {
                false
            }
        }
        HandleKind::EvalRun => super::eval::close_eval_run(reg, handle)?,
        HandleKind::AgentStream => super::stream::close_handle(handle),
        HandleKind::ControlPlane => super::control_plane::close_handle(handle),
        HandleKind::Session => super::sessions::close_handle(handle),
        // One mailbox kind: the in-memory mailbox and the durable one (created with a `path`).
        HandleKind::Mailbox => {
            reg.mailboxes.remove(handle).is_some() || reg.durable_mailboxes.remove(handle).is_some()
        }
        HandleKind::Permissions => reg.permissions.remove(handle).is_some(),
        HandleKind::DataPlanePolicy => {
            reg.host_callbacks.retain(|(owner, _), _| owner != handle);
            reg.data_plane_policies.remove(handle).is_some()
        }
        HandleKind::Masker => reg.maskers.remove(handle).is_some(),
        HandleKind::WorkflowStore => reg.workflow_stores.remove(handle).is_some(),
        HandleKind::WorkflowPositions => reg.workflow_positions.remove(handle).is_some(),
        HandleKind::RunnerRegisters => reg.runner_registers.remove(handle).is_some(),
        HandleKind::WorkflowGraph => reg.workflow_graphs.remove(handle).is_some(),
        HandleKind::McpServer => reg.mcp_servers.remove(handle).is_some(),
        HandleKind::Persistence => {
            if let Some(logger) = reg.persistence.get(handle) {
                // Closing a persistence handle is a durability boundary. Flush
                // before removing it so callers in every language observe the
                // same close semantics, including connector-backed stores.
                logger.flush().map_err(|error| error.to_string())?;
            }
            super::persistence::forget_db_path(handle);
            reg.persistence.remove(handle).is_some()
        }
        HandleKind::ApprovalSession => reg.approval_sessions.remove(handle).is_some(),
        HandleKind::Context => {
            reg.context_persistence.remove(handle);
            reg.context_storage_dirs.remove(handle);
            reg.context_blackboard_only.remove(handle);
            reg.contexts.remove(handle).is_some()
        }
        HandleKind::DocumentIndex => reg.document_indexes.remove(handle).is_some(),
        HandleKind::Memory => {
            reg.memory_persistence.remove(handle);
            reg.memories.remove(handle).is_some()
        }
        HandleKind::Bm25 => reg.bm25.remove(handle).is_some(),
        HandleKind::Scratchpad => reg.scratchpads.remove(handle).is_some(),
        HandleKind::Skills => reg.skills.remove(handle).is_some(),
        HandleKind::AgentsMd => reg.agents_md.remove(handle).is_some(),
        HandleKind::Plan => reg.plans.remove(handle).is_some(),
        HandleKind::CycleDetector => reg.cycle_detectors.remove(handle).is_some(),
        HandleKind::Metrics => reg.metrics.remove(handle).is_some(),
        HandleKind::OTelExporter => {
            if let Some((_, exporter)) = reg.otel_exporters.remove(handle) {
                exporter.lock().cancellation.cancel();
                true
            } else {
                false
            }
        }
        HandleKind::Guardrail => reg.guardrails.remove(handle).is_some(),
        HandleKind::AsyncJobs => reg.async_jobs.remove(handle).is_some(),
        HandleKind::AsyncFleet => super::async_fleet::close_fleet(reg, handle).is_some(),
        HandleKind::A2A => reg.a2a_logs.remove(handle).is_some(),
        HandleKind::AguiStream => {
            if let Some((_, stream)) = reg.agui_streams.remove(handle) {
                stream.dispose();
                true
            } else {
                false
            }
        }
        HandleKind::McpClient => {
            if let Some((_, client)) = reg.mcp_clients.remove(handle) {
                super::run_on_shared_ffi_runtime_no_enter(async move { client.close().await })?;
                true
            } else {
                false
            }
        }
    };
    Ok(closed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handle_prefixes_are_recognized_without_changing_semantics() {
        let cases = [
            ("sb_1", HandleKind::Sandbox),
            ("obj_1", HandleKind::ObjectTable),
            ("blob_1", HandleKind::BlobTable),
            ("events_1", HandleKind::EventBus),
            ("sub_1", HandleKind::EventSubscription),
            ("mailbox_1", HandleKind::Mailbox),
            ("perm_1", HandleKind::Permissions),
            ("policy_1", HandleKind::DataPlanePolicy),
            ("masker_1", HandleKind::Masker),
            ("wal_1", HandleKind::Persistence),
            ("cp_1", HandleKind::ControlPlane),
            ("context_1", HandleKind::Context),
            ("mem_1", HandleKind::Memory),
            ("bm25_1", HandleKind::Bm25),
            ("scratch_1", HandleKind::Scratchpad),
            ("skills_1", HandleKind::Skills),
            ("agentsmd_1", HandleKind::AgentsMd),
            ("plan_1", HandleKind::Plan),
            ("cycle_1", HandleKind::CycleDetector),
            ("metrics_1", HandleKind::Metrics),
            ("guardrail_1", HandleKind::Guardrail),
            ("async_jobs_1", HandleKind::AsyncJobs),
            ("async_fleet_1", HandleKind::AsyncFleet),
            ("a2a_1", HandleKind::A2A),
            ("mcp_client_1", HandleKind::McpClient),
            ("evalrun_1", HandleKind::EvalRun),
        ];
        for (handle, expected) in cases {
            assert_eq!(handle_kind(handle), Some(expected), "{handle}");
        }
        assert_eq!(handle_kind("unknown_1"), None);
        assert_eq!(handle_kind("sb"), None);
    }

    #[test]
    fn close_returns_false_for_unknown_and_already_closed_handles() {
        let registry = UniversalHandleRegistry::default();
        assert!(!close_registered_handle(&registry, "unknown_1").unwrap());
        assert!(!close_registered_handle(&registry, "sb_missing").unwrap());
    }

    #[test]
    fn close_removes_registered_handle() {
        let registry = UniversalHandleRegistry::default();
        registry
            .contexts
            .insert("context_test".into(), ContextStore::new());
        assert!(close_registered_handle(&registry, "context_test").unwrap());
        assert!(!registry.contexts.contains_key("context_test"));
    }

    #[test]
    fn closing_event_bus_removes_and_unsubscribes_all_registered_subscriptions() {
        let registry = UniversalHandleRegistry::default();
        let bus_handle = "events_test".to_string();
        let bus = EventBus::new();
        let (first_receiver, first_id) = bus.subscribe_with_id("topic.one");
        let (second_receiver, second_id) = bus.subscribe_with_id("topic.*");
        registry.event_buses.insert(bus_handle.clone(), bus);
        registry.event_subscriptions.insert(
            "sub_first".into(),
            (
                bus_handle.clone(),
                first_id,
                Arc::new(ParkingMutex::new(first_receiver)),
            ),
        );
        registry.event_subscriptions.insert(
            "sub_second".into(),
            (
                bus_handle.clone(),
                second_id,
                Arc::new(ParkingMutex::new(second_receiver)),
            ),
        );

        assert!(close_registered_handle(&registry, &bus_handle).unwrap());
        assert!(!registry.event_buses.contains_key(&bus_handle));
        assert!(!registry.event_subscriptions.contains_key("sub_first"));
        assert!(!registry.event_subscriptions.contains_key("sub_second"));
    }

    #[test]
    fn closing_subscription_unsubscribes_when_bus_exists() {
        let registry = UniversalHandleRegistry::default();
        let bus_handle = "events_subscription_test".to_string();
        let bus = EventBus::new();
        let (receiver, subscriber_id) = bus.subscribe_with_id("topic.*");
        registry.event_buses.insert(bus_handle.clone(), bus);
        registry.event_subscriptions.insert(
            "sub_subscription_test".into(),
            (
                bus_handle.clone(),
                subscriber_id,
                Arc::new(ParkingMutex::new(receiver)),
            ),
        );

        assert!(close_registered_handle(&registry, "sub_subscription_test").unwrap());
        assert!(!registry
            .event_subscriptions
            .contains_key("sub_subscription_test"));
        assert!(!registry
            .event_buses
            .get(&bus_handle)
            .unwrap()
            .unsubscribe(subscriber_id));
    }

    #[test]
    fn closing_subscription_succeeds_when_bus_is_already_missing() {
        let registry = UniversalHandleRegistry::default();
        let detached_bus = EventBus::new();
        let (receiver, subscriber_id) = detached_bus.subscribe_with_id("topic.*");
        registry.event_subscriptions.insert(
            "sub_orphaned".into(),
            (
                "events_missing".into(),
                subscriber_id,
                Arc::new(ParkingMutex::new(receiver)),
            ),
        );

        assert!(close_registered_handle(&registry, "sub_orphaned").unwrap());
        assert!(!registry.event_subscriptions.contains_key("sub_orphaned"));
    }

    #[test]
    fn closing_persistence_handle_flushes_before_removing_it() {
        use crate::persistence::{OverflowPolicy, SqliteWalLogger, WalMode};

        let directory = tempfile::tempdir().unwrap();
        let logger = SqliteWalLogger::new_with_mode(
            directory.path().join("close-flush.sqlite3"),
            WalMode::Tiered,
            16,
            OverflowPolicy::Reject,
        )
        .unwrap();
        logger
            .start_trace("trace-close", "agent", "prompt", 1.0)
            .unwrap();
        assert_eq!(logger.ring_buffer_stats().2, 1);

        let registry = UniversalHandleRegistry::default();
        registry
            .persistence
            .insert("wal_close_flush".into(), logger.clone());
        assert!(close_registered_handle(&registry, "wal_close_flush").unwrap());
        assert_eq!(logger.ring_buffer_stats().2, 0);
        assert!(!registry.persistence.contains_key("wal_close_flush"));
    }

    /// Every facade handle kind closes through `handle.close` (no SDK picks a close operation per kind).
    #[test]
    fn every_facade_handle_kind_closes_through_handle_close() {
        let facades: serde_json::Value =
            serde_json::from_str(include_str!("../../../../sdks/c/abi/facades.json")).unwrap();
        let kinds = facades["handle_kinds"].as_object().unwrap();
        assert!(kinds.len() > 20);
        for (kind, spec) in kinds {
            assert_eq!(spec["close"], "handle.close", "{kind}");
        }
    }

    #[test]
    fn handle_close_tears_down_permissions_mailboxes_and_unknown_handles() {
        let invoke = |op: &str, args: serde_json::Value| -> serde_json::Value {
            serde_json::from_str(&super::super::ish_invoke_json(op, &args.to_string())).unwrap()
        };
        let created = invoke("permissions.create", serde_json::json!({}));
        let handle = created["data"]["handle"].as_str().unwrap().to_owned();
        let closed = invoke("handle.close", serde_json::json!({"handle": handle}));
        assert_eq!(closed["data"], serde_json::json!({"closed": true}));
        let again = invoke("handle.close", serde_json::json!({"handle": handle}));
        assert_eq!(again["data"], serde_json::json!({"closed": false}));
        let unknown = invoke("handle.close", serde_json::json!({"handle": "nothing_1"}));
        assert_eq!(unknown["data"], serde_json::json!({"closed": false}));
        // A stopped control plane, an MCP client and the removed per-kind close operations.
        for removed in [
            "permissions.remove",
            "mcp.transport.close",
            "events.durable_mailbox.close",
        ] {
            let out = invoke(removed, serde_json::json!({"handle": "x_1"}));
            assert_eq!(out["ok"], false, "{removed}");
        }
    }

    #[cfg(feature = "server")]
    #[test]
    fn handle_close_stops_a_control_plane_server() {
        let invoke = |op: &str, args: serde_json::Value| -> serde_json::Value {
            serde_json::from_str(&super::super::ish_invoke_json(op, &args.to_string())).unwrap()
        };
        let root = tempfile::tempdir().unwrap();
        let started = invoke(
            "control_plane.start",
            serde_json::json!({"port": 0, "workspace": root.path().to_string_lossy(),
                "admin_api_key": "handle-close-admin-key-32-characters-x"}),
        );
        assert_eq!(started["ok"], true, "{started}");
        let handle = started["data"]["handle"].as_str().unwrap().to_owned();
        assert!(handle.starts_with("cp_"));
        let closed = invoke("handle.close", serde_json::json!({"handle": handle}));
        assert_eq!(closed["data"], serde_json::json!({"closed": true}));
        // Stopped: its status is refused and a second close is false.
        assert_eq!(
            invoke(
                "control_plane.status",
                serde_json::json!({"handle": handle})
            )["ok"],
            false
        );
        let again = invoke("handle.close", serde_json::json!({"handle": handle}));
        assert_eq!(again["data"], serde_json::json!({"closed": false}));
    }
}
