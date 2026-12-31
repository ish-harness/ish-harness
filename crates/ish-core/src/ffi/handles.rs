use crate::caps::Sandbox;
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
use crate::search::{Bm25Index, LwwScratchpad};
use crate::skills::SkillCatalog;
use dashmap::DashMap;
use parking_lot::Mutex as ParkingMutex;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

pub const MAX_OTEL_EXPORTS_IN_FLIGHT: usize = 16;

/// At most one warning of a failed export per exporter in this time; the next one counts the rest.
const EXPORT_FAILURE_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// The log of an exporter's failed exports: when it last warned and how many failures it kept quiet.
#[derive(Default)]
pub struct ExportFailureLog(ParkingMutex<(Option<Instant>, u64)>);

impl ExportFailureLog {
    /// Warns of one failed export. `reason` must hold no key or header value.
    pub(crate) fn warn(&self, reason: &str) {
        let mut state = self.0.lock();
        if state
            .0
            .is_some_and(|last| last.elapsed() < EXPORT_FAILURE_LOG_INTERVAL)
        {
            state.1 += 1;
            return;
        }
        let quiet = std::mem::take(&mut state.1);
        state.0 = Some(Instant::now());
        drop(state);
        if quiet == 0 {
            crate::warnings::ish_warn!("OTel export failed: {reason}");
        } else {
            crate::warnings::ish_warn!(
                "OTel export failed: {reason} ({quiet} earlier failures not logged)"
            );
        }
    }
}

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
    /// The spans kept with `export_to_memory`.
    pub(crate) spans: super::lifecycle::SpanLog,
    pub in_flight: Arc<Semaphore>,
    pub cancellation: CancellationToken,
    pub failures: Arc<ExportFailureLog>,
}

#[derive(Default)]
pub(crate) struct EventFailureBuffer {
    pub capacity: usize,
    pub rows: VecDeque<serde_json::Value>,
}

pub type EventSubscription = (
    String,
    u64,
    Arc<ParkingMutex<ish_storage::mailbox::Subscription>>,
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
    /// The token of the run's claim in its store.
    pub claim_owner: Option<String>,
    pub terminal: bool,
    pub finalizing: bool,
    pub created_at: Instant,
    /// The handles the run's request names (its persistence handle), open while the run is.
    pub(crate) _pins: Pins,
}

/// A claimed approval-resume session held in Rust: the engine session plus the persistence logger it was
/// claimed on. Revision, claim token and snapshot are threaded here, so hosts never carry them between calls.
pub(crate) struct ApprovalSessionState {
    pub session: crate::engine::approval_resume::ApprovalResumeSession,
    pub logger: SqliteWalLogger,
    pub finished: bool,
}

/// The persistence stores by handle. A lookup answers the store itself (a store is shared by its
/// clones), never a guard of the map: a store call can reach the host (a store a host connector
/// backs), whose handler may open or close another store, and that must not wait for a guard held
/// across the call. The map is private to this type, so no caller can hold one.
#[derive(Default)]
pub struct Stores(DashMap<String, SqliteWalLogger>);

impl Stores {
    /// The store open under `handle`.
    pub fn get(&self, handle: &str) -> Option<SqliteWalLogger> {
        self.0.get(handle).map(|store| store.value().clone())
    }

    /// Open `store` under `handle`; answers the store it replaces.
    pub fn insert(&self, handle: String, store: SqliteWalLogger) -> Option<SqliteWalLogger> {
        self.0.insert(handle, store)
    }

    /// Take the store out from under `handle`.
    pub fn remove(&self, handle: &str) -> Option<SqliteWalLogger> {
        self.0.remove(handle).map(|(_, store)| store)
    }

    pub fn contains_key(&self, handle: &str) -> bool {
        self.0.contains_key(handle)
    }

    /// For a test: wait for the part of the map that holds `handle` as a writer does (an open or a
    /// close of a store there). It returns once no guard of that part is held.
    #[cfg(test)]
    pub(crate) fn write_through(&self, handle: &str) {
        drop(self.0.get_mut(handle));
    }
}

/// Process-wide storage for opaque handles exposed by the C ABI.
pub struct UniversalHandleRegistry {
    pub sandboxes: DashMap<String, Sandbox>,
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
    pub persistence: Stores,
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
    pub(crate) sandbox_backends: DashMap<String, super::host_sandbox::HostPlaces>,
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
            persistence: Stores::default(),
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
            sandbox_backends: DashMap::new(),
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
    SandboxBackend,
    A2A,
    AguiStream,
    McpClient,
    EvalRun,
    AgentStream,
    ControlPlane,
    Session,
    AgentHost,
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
        ("sandbox_backend_", HandleKind::SandboxBackend),
        ("a2a_", HandleKind::A2A),
        ("agui_stream_", HandleKind::AguiStream),
        ("mcp_client_", HandleKind::McpClient),
        ("evalrun_", HandleKind::EvalRun),
        (super::stream::STREAM_HANDLE_PREFIX, HandleKind::AgentStream),
        (super::sessions::SESSION_PREFIX, HandleKind::Session),
        (super::sessions::EVENTS_PREFIX, HandleKind::Session),
        (super::sessions::HTTP_PREFIX, HandleKind::Session),
        (super::agent_host::HANDLE_PREFIX, HandleKind::AgentHost),
        (
            super::control_plane::HANDLE_PREFIX,
            HandleKind::ControlPlane,
        ),
    ]
    .into_iter()
    .find_map(|(prefix, kind)| handle.starts_with(prefix).then_some(kind))
}

/// Closes `handle`, for the tests of each kind of handle.
#[cfg(test)]
pub(super) fn close_registered_handle(
    reg: &UniversalHandleRegistry,
    handle: &str,
) -> Result<bool, String> {
    close_registered_reporting(reg, handle, &mut Left::default())
}

/// Takes the sandbox `handle` out of the registry.
fn take_sandbox(reg: &UniversalHandleRegistry, handle: &str) -> Option<Sandbox> {
    reg.sandbox_execution.remove(handle);
    reg.sandboxes.remove(handle).map(|(_, sandbox)| sandbox)
}

/// The close-time work of a sandbox: a non-isolated one ends what its runs left running (every process of each
/// call that no session owns, with the supervisor's end-all; a session's jobs end at its close). The processes
/// that could not be ended. A separate sandbox is removed with everything in it.
fn end_sandbox_processes(sandbox: &Sandbox) -> Left {
    let sandbox = match sandbox {
        Sandbox::Local(sandbox) => sandbox,
        Sandbox::Separate(sandbox) => {
            let sandbox = sandbox.clone();
            let left =
                super::run_on_shared_ffi_runtime_no_enter(async move { sandbox.close().await });
            return Left {
                messages: left.unwrap_or_default(),
                ..Left::default()
            };
        }
    };
    let Some(jobs) = sandbox.job_controller().filter(|jobs| !jobs.isolated()) else {
        return Left::default();
    };
    Left {
        processes: super::run_on_shared_ffi_runtime_no_enter(
            async move { jobs.end_unowned().await },
        )
        .unwrap_or_default(),
        ..Left::default()
    }
}

/// What a close could not end.
#[derive(Default)]
struct Left {
    /// Processes of this machine.
    processes: Vec<u32>,
    /// What a separate sandbox said about its removal.
    messages: Vec<String>,
}

/// Closes a registered handle, adding to `left` the processes the close could not end.
fn close_registered_reporting(
    reg: &UniversalHandleRegistry,
    handle: &str,
    left: &mut Left,
) -> Result<bool, String> {
    let Some(kind) = handle_kind(handle) else {
        return Ok(false);
    };
    let closed = match kind {
        HandleKind::Sandbox => match take_sandbox(reg, handle) {
            Some(sandbox) => {
                let more = end_sandbox_processes(&sandbox);
                left.processes.extend(more.processes);
                left.messages.extend(more.messages);
                true
            }
            None => false,
        },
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
        HandleKind::AgentHost => super::agent_host::close_handle(handle),
        // One mailbox kind: the in-memory mailbox and the durable one (created with a `path`).
        HandleKind::Mailbox => {
            reg.mailboxes.remove(handle).is_some() || reg.durable_mailboxes.remove(handle).is_some()
        }
        HandleKind::Permissions => reg.permissions.remove(handle).is_some(),
        HandleKind::DataPlanePolicy => {
            // The policy goes first: a host callback registered for it from now on fails its
            // second owner check (`keep_host_callback`), and one registered before is removed here.
            let removed = reg.data_plane_policies.remove(handle).is_some();
            super::test_pause::at("data_policy.close.policy_removed", handle);
            let kept: Vec<_> = reg
                .host_callbacks
                .iter()
                .filter(|entry| entry.key().0 == handle)
                .map(|entry| entry.key().clone())
                .collect();
            for key in kept {
                // Dropped after `remove` returned, so the host's close notice runs outside the
                // map's shard lock.
                drop(reg.host_callbacks.remove(&key));
            }
            removed
        }
        HandleKind::Masker => reg.maskers.remove(handle).is_some(),
        HandleKind::WorkflowStore => reg.workflow_stores.remove(handle).is_some(),
        HandleKind::WorkflowPositions => reg.workflow_positions.remove(handle).is_some(),
        HandleKind::RunnerRegisters => reg.runner_registers.remove(handle).is_some(),
        HandleKind::WorkflowGraph => reg.workflow_graphs.remove(handle).is_some(),
        HandleKind::McpServer => reg.mcp_servers.remove(handle).is_some(),
        HandleKind::Persistence => {
            // The flush may call a host connector, which may open or close another store
            // meanwhile: the store is taken out of the map, with no guard of it ([`Stores`]).
            let logger = reg.persistence.get(handle);
            if let Some(logger) = logger {
                // Closing a persistence handle is a durability boundary. Flush
                // before removing it so callers in every language observe the
                // same close semantics, including connector-backed stores.
                if let Err(error) = logger.flush() {
                    // A quiesced host is never called again: what its connector did not take is
                    // lost, and the store closes all the same.
                    if !(logger.is_connector_backed() && super::completion::hosts_quiesced()) {
                        return Err(error.to_string());
                    }
                    warn_unwritten(&logger, &error.to_string());
                }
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
        // A sandbox made with it keeps the functions until it is closed itself.
        HandleKind::SandboxBackend => reg.sandbox_backends.remove(handle).is_some(),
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

// --- handle.close, handle.release and pins ------------------------------------------------------

/// `handle.close`: close the handle now, with all its close-time work, whether or not core objects
/// still pin it (the caller asked). A released handle is not closed again. The response: whether a
/// handle was closed and, when processes of a sandbox's calls could not be ended, the `warnings`
/// naming them.
pub(super) fn close_handle_now(
    reg: &UniversalHandleRegistry,
    handle: &str,
) -> Result<serde_json::Value, String> {
    // A released handle is closed by its last pin: for its host it is gone already.
    if release_pending(handle) {
        return Ok(serde_json::json!({ "closed": false }));
    }
    let mut left = Left::default();
    let closed = super::host_storage::for_a_caller(|| close_unpinned(reg, handle, &mut left));
    // A store's connector failed to close: the handle is closed, and the caller hears why. A close
    // that fails for another reason answers that, so the connector's failure is warned of.
    let failure = super::host_storage::take_close_failure();
    if let (Err(_), Some(failure)) = (&closed, &failure) {
        super::host_storage::warn_close_failure(failure);
    }
    let closed = closed?;
    if let Some(failure) = failure {
        return Err(failure);
    }
    let mut response = serde_json::json!({ "closed": closed });
    let survivors = crate::caps::jobs::survivors_warning(&left.processes);
    let survivors = survivors.map(|warning| (warning.code.to_string(), warning.message));
    let unfinished = left
        .messages
        .into_iter()
        .map(|message| ("cleanup_incomplete".to_string(), message));
    let warnings: Vec<_> = survivors
        .into_iter()
        .chain(unfinished)
        .map(|(code, message)| serde_json::json!({"code": code, "message": message}))
        .collect();
    if !warnings.is_empty() {
        response["warnings"] = warnings.into();
    }
    Ok(response)
}

fn close_unpinned(
    reg: &UniversalHandleRegistry,
    handle: &str,
    left: &mut Left,
) -> Result<bool, String> {
    if let Some(stopped) = super::http_listener::close(handle) {
        super::uses::forget(handle);
        return Ok(stopped);
    }
    close_registered_reporting(reg, handle, left).inspect(|closed| {
        if *closed {
            super::uses::forget(handle);
        }
    })
}

/// `handle.release`: the SDK object that owned `handle` was collected (or dropped without `close()`).
/// A second release or close answers `closed: false`. A handle no core object pins is out of its
/// table when the call answers, with the work `handle.close` does still to run; a pinned one stays
/// open for what pins it and is closed when its last pin drops. `closed` says whether this call closed it (or started closing it):
/// false for an unknown or already closed id, of every kind. Its caller (a finalizer thread) does not
/// wait for close-time work, a flush or a session's end included: see [`close_released`] (only when
/// no thread can be started does that work run on the calling thread).
pub(super) fn release_handle(reg: &UniversalHandleRegistry, handle: &str) -> Result<bool, String> {
    {
        let mut table = pin_table().lock();
        if let Some(entry) = table.get_mut(handle) {
            entry.release_pending = true;
            drop(table);
            wake_pin_watchers([handle]);
            return Ok(false);
        }
    }
    close_released(reg, handle, true)
}

/// The waiters on each handle's pins and release ([`watch_pins`]), and how many watch it.
type PinWatchers = ParkingMutex<HashMap<String, (Arc<tokio::sync::Notify>, usize)>>;

fn pin_watchers() -> &'static PinWatchers {
    static WATCHERS: OnceLock<PinWatchers> = OnceLock::new();
    WATCHERS.get_or_init(Default::default)
}

/// A watch on one handle's pins: [`PinWatch::changed`] is notified when a pin on the handle drops or
/// `handle.release` arrives for it, so a waiter for either needs no polling.
pub(crate) struct PinWatch {
    handle: String,
    changed: Arc<tokio::sync::Notify>,
}

impl PinWatch {
    pub(crate) fn changed(&self) -> &tokio::sync::Notify {
        &self.changed
    }
}

impl Drop for PinWatch {
    fn drop(&mut self) {
        let mut watchers = pin_watchers().lock();
        if let Some((_, count)) = watchers.get_mut(&self.handle) {
            *count -= 1;
            if *count == 0 {
                watchers.remove(&self.handle);
            }
        }
    }
}

/// Watch `handle`'s pins and release.
pub(crate) fn watch_pins(handle: &str) -> PinWatch {
    let mut watchers = pin_watchers().lock();
    let (changed, count) = watchers
        .entry(handle.to_owned())
        .or_insert_with(|| (Arc::new(tokio::sync::Notify::new()), 0));
    *count += 1;
    PinWatch {
        handle: handle.to_owned(),
        changed: changed.clone(),
    }
}

fn wake_pin_watchers<'a>(handles: impl IntoIterator<Item = &'a str>) {
    let watchers = pin_watchers().lock();
    if watchers.is_empty() {
        return;
    }
    for handle in handles {
        if let Some((changed, _)) = watchers.get(handle) {
            changed.notify_waiters();
        }
    }
}

/// Whether the close of `handle` waits: a session ends its turn and jobs, an MCP client its
/// transport, a control plane or HTTP server its connections. With `disk_io`, also a close that
/// writes to disk or waits for processes: a persistence handle flushes, an eval run finalizes into
/// its persistence, a sandbox that is not isolated ends the processes its runs left (through the job
/// supervisor, which answers each end within seconds, not at once). Closing any other kind only
/// drops Rust objects.
fn close_waits(handle: &str, disk_io: bool) -> bool {
    match handle_kind(handle) {
        Some(HandleKind::Session | HandleKind::McpClient | HandleKind::ControlPlane) => true,
        Some(HandleKind::Persistence | HandleKind::EvalRun | HandleKind::Sandbox) => disk_io,
        Some(_) => false,
        None => handle.starts_with("http_server_"),
    }
}

/// Whether closing `handle` calls back into the host: a store a host connector backs flushes
/// through it. (An evaluation run with a claim in such a store hands the claim's release to a
/// thread itself, however it is closed.)
/// Such a close runs on a Rust thread of its own even when the last pin dropped: the
/// thread that dropped it may be the host thread that has to answer the flush (a JavaScript thread
/// blocked in the call that dropped the pin), so flushing there would never end.
fn close_calls_host(reg: &UniversalHandleRegistry, handle: &str) -> bool {
    match handle_kind(handle) {
        Some(HandleKind::Persistence) => reg
            .persistence
            .get(handle)
            .is_some_and(|logger| logger.is_connector_backed()),
        _ => false,
    }
}

/// Warns of a store that is closed with operations its last flush could not write.
fn warn_unwritten(logger: &SqliteWalLogger, error: &str) {
    crate::warnings::ish_warn!(
        "a persistence store closed with unwritten operations ({}), which are lost: {}",
        logger.unwritten(),
        ish_data_plane::callback_failure::strip(error)
    );
}

/// The close-time work of a handle already taken out of its table.
type Close = Box<dyn FnOnce() + Send>;

/// Takes a handle whose close waits out of its table at once and gives back the work left to do, or
/// `None` when the handle is not open. No later call, a second release included, finds it.
fn detach(reg: &'static UniversalHandleRegistry, handle: &str) -> Option<Close> {
    match handle_kind(handle) {
        Some(HandleKind::Session) => super::sessions::detach_handle(handle),
        Some(HandleKind::McpClient) => {
            let (_, client) = reg.mcp_clients.remove(handle)?;
            Some(Box::new(move || {
                let _ =
                    super::run_on_shared_ffi_runtime_no_enter(async move { client.close().await });
            }))
        }
        Some(HandleKind::ControlPlane) => super::control_plane::detach_handle(handle),
        Some(HandleKind::Persistence) => {
            let logger = reg.persistence.remove(handle)?;
            super::persistence::forget_db_path(handle);
            Some(Box::new(move || {
                // Nobody can close this store again, so a failed flush is what is lost.
                if let Err(error) = logger.flush() {
                    warn_unwritten(&logger, &error.to_string());
                }
            }))
        }
        Some(HandleKind::EvalRun) => super::eval::detach_eval_run(reg, handle),
        Some(HandleKind::Sandbox) => {
            let sandbox = take_sandbox(reg, handle)?;
            Some(Box::new(move || {
                end_sandbox_processes(&sandbox);
            }))
        }
        _ => super::http_listener::detach(handle),
    }
}

/// Close a released handle. The kinds whose close waits ([`close_waits`]) close on a Rust thread of
/// their own: the handle closes all the same, and no finalizer or destructor waits for it. With
/// `from_finalizer` (`handle.release` itself) a close that writes to disk does too; a handle whose
/// last pin dropped flushes on the thread that dropped it, which is never a runtime worker
/// ([`Pins`]), so the object that held it has finished its writes when it is gone; except a store a
/// host connector backs, which flushes on a thread of its own ([`close_calls_host`]).
fn close_released(
    reg: &UniversalHandleRegistry,
    handle: &str,
    from_finalizer: bool,
) -> Result<bool, String> {
    if handle_kind(handle) == Some(HandleKind::AsyncFleet) {
        // Its job threads are joined on a Rust thread of the fleet's own.
        let released = super::async_fleet::release_fleet(reg, handle).is_some();
        if released {
            super::uses::forget(handle);
        }
        return Ok(released);
    }
    if (close_waits(handle, from_finalizer) || close_calls_host(reg, handle))
        && std::ptr::eq(reg, global_registry())
    {
        // Out of its table now, so the handle cannot be used once this call answers; only the
        // close-time work is left for the thread.
        let Some(close) = detach(global_registry(), handle) else {
            return Ok(false);
        };
        super::uses::forget(handle);
        let pause_key = handle.to_string();
        close_off_thread(move || {
            super::test_pause::at("release.close_begins", &pause_key);
            close();
        });
        return Ok(true);
    }
    close_unpinned(reg, handle, &mut Left::default())
}

/// Run `work` on a Rust thread of its own, not waited for; `false` when no thread can be started
/// (`work` is dropped, not run).
pub(super) fn try_off_thread(work: impl FnOnce() + Send + 'static) -> bool {
    !refuse_threads_for_test()
        && std::thread::Builder::new()
            .name("ish-handle-release".into())
            .spawn(move || {
                work();
                super::host_threads::leave();
            })
            .is_ok()
}

/// Run `close` (close-time work that may block) on a Rust thread of its own. When no thread can be
/// started it runs here, off the runtime worker if this is one: the handle then closes late for this
/// caller rather than stay open for the life of the process.
pub(super) fn close_off_thread(close: impl FnOnce() + Send + 'static) {
    let work = Arc::new(ParkingMutex::new(Some(close)));
    let taken = work.clone();
    let spawned = !refuse_threads_for_test()
        && std::thread::Builder::new()
            .name("ish-handle-release".into())
            .spawn(move || {
                if let Some(close) = taken.lock().take() {
                    close();
                }
                super::host_threads::leave();
            })
            .is_ok();
    if !spawned {
        if let Some(close) = work.lock().take() {
            super::off_the_worker(close);
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Set by a test: starting a closer thread fails on this thread.
    static REFUSE_THREADS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn refuse_threads_for_test() -> bool {
    REFUSE_THREADS.with(std::cell::Cell::get)
        || super::test_pause::thread_refused("ish-handle-release")
}

#[cfg(not(test))]
fn refuse_threads_for_test() -> bool {
    false
}

/// The pins on one handle id.
struct PinEntry {
    /// Live core objects that name the handle (an entry with no pins is removed).
    count: usize,
    /// `handle.release` arrived while pinned: the handle closes when `count` drops to zero.
    release_pending: bool,
}

fn pin_table() -> &'static ParkingMutex<HashMap<String, PinEntry>> {
    static PINS: OnceLock<ParkingMutex<HashMap<String, PinEntry>>> = OnceLock::new();
    PINS.get_or_init(Default::default)
}

/// Whether `text` is a handle id a core object pins: any id of the handle registry, session, control
/// plane or agent HTTP server families, except an agent stream (releasing a stream ends its run, so the
/// run never holds it open).
fn pinnable(text: &str) -> bool {
    match handle_kind(text) {
        Some(HandleKind::AgentStream) => false,
        Some(_) => true,
        None => text.starts_with("http_server_"),
    }
}

/// Every handle id a request names: each string value anywhere in it (nested agent definitions,
/// tool payloads, subagents) that is a handle id. One rule for every object, so a new handle field
/// is pinned without being listed anywhere.
fn named_handles(value: &serde_json::Value, found: &mut Vec<String>) {
    match value {
        serde_json::Value::String(text) => {
            if pinnable(text) && !found.iter().any(|known| known == text) {
                found.push(text.clone());
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                named_handles(item, found);
            }
        }
        serde_json::Value::Object(members) => {
            for member in members.values() {
                named_handles(member, found);
            }
        }
        _ => {}
    }
}

/// Every handle id `value` names, stream handles among them.
pub(crate) fn handles_named(value: &serde_json::Value) -> Vec<String> {
    let (mut found, mut streams) = (Vec::new(), Vec::new());
    named_handles(value, &mut found);
    stream_handles(value, &mut streams);
    found.append(&mut streams);
    found
}

fn stream_handles(value: &serde_json::Value, found: &mut Vec<String>) {
    match value {
        serde_json::Value::String(text) => {
            if handle_kind(text) == Some(HandleKind::AgentStream) {
                found.push(text.clone());
            }
        }
        serde_json::Value::Array(items) => {
            items.iter().for_each(|item| stream_handles(item, found))
        }
        serde_json::Value::Object(members) => members
            .values()
            .for_each(|member| stream_handles(member, found)),
        _ => {}
    }
}

/// The pins of one long-lived core object (a session host, an eval run, a fleet, an HTTP server, a
/// run or operation in progress) on every handle its request names. Taken when the object is created
/// and dropped with it, on every path (closed, released, failed to start), so a pin cannot leak.
///
/// No cycle can form: an object pins only ids that existed when its request was written, and its own
/// id is minted after that, so every pin points from a newer object to strictly older handles. Closing
/// a released handle when its last pin drops may drop the pins of the object it owned, which closes
/// what that object kept open, and so on down the chain.
#[derive(Default)]
pub(crate) struct Pins(Vec<String>);

impl Pins {
    /// Pin every handle `request` names.
    pub(crate) fn of(request: &serde_json::Value) -> Self {
        let mut ids = Vec::new();
        named_handles(request, &mut ids);
        if !ids.is_empty() {
            let mut table = pin_table().lock();
            for id in &ids {
                table
                    .entry(id.clone())
                    .or_insert(PinEntry {
                        count: 0,
                        release_pending: false,
                    })
                    .count += 1;
            }
        }
        Pins(ids)
    }

    /// The pins of one operation while it runs: every handle its request names, except for
    /// `handle.close` and `handle.release`, which must not see a pin of their own. The one rule every
    /// entry point that runs an operation applies (`ish_invoke_json`, the spawned calls).
    pub(crate) fn of_operation(operation: &str, request: &serde_json::Value) -> Self {
        if matches!(operation, "handle.close" | "handle.release") {
            return Self::default();
        }
        Self::of(request)
    }

    /// The pins of a spawned call of entry point `entry` while it runs, from its request: a
    /// catalog operation call (`ish_ffi_call` and `ish_ffi_call_with_completion_handlers`, whose request
    /// is `{"operation", "payload"}`) follows [`Self::of_operation`]; any other entry point's request
    /// pins every handle it names. Nothing for a null request (its text was not JSON).
    pub(crate) fn of_call(entry: &str, request: &serde_json::Value) -> Self {
        let operation = request.get("operation").and_then(serde_json::Value::as_str);
        match operation {
            Some(operation)
                if matches!(
                    entry,
                    "ish_ffi_call" | "ish_ffi_call_with_completion_handlers"
                ) =>
            {
                Self::of_operation(
                    operation,
                    request.get("payload").unwrap_or(&serde_json::Value::Null),
                )
            }
            _ => Self::of(request),
        }
    }

    #[cfg(test)]
    pub(crate) fn ids(&self) -> &[String] {
        &self.0
    }
}

impl Drop for Pins {
    fn drop(&mut self) {
        if self.0.is_empty() {
            return;
        }
        let mut released = Vec::new();
        {
            let mut table = pin_table().lock();
            for id in &self.0 {
                let last = table.get_mut(id).is_some_and(|entry| {
                    entry.count -= 1;
                    entry.count == 0
                });
                if last {
                    // A released one stays listed until its close took it out of its table, so no new
                    // call finds it in between.
                    match table.get(id).is_some_and(|entry| entry.release_pending) {
                        true => released.push(id.clone()),
                        false => drop(table.remove(id)),
                    }
                }
            }
        }
        wake_pin_watchers(self.0.iter().map(String::as_str));
        if released.is_empty() {
            return;
        }
        let close = move || {
            for id in released.into_iter().map(ReleasedPins) {
                if let Err(error) = close_released(global_registry(), &id.0, false) {
                    crate::warnings::ish_warn!(
                        "closing a released handle failed: {}",
                        ish_data_plane::callback_failure::strip(&error)
                    );
                }
            }
        };
        // Close-time work may block (a persistence flush, a session close); never inside a Tokio worker.
        if tokio::runtime::Handle::try_current().is_ok() {
            close_off_thread(close);
        } else {
            close();
        }
    }
}

/// The entry of a released handle whose last pin dropped; it leaves the pin table when its close has
/// taken the handle, however that ends.
struct ReleasedPins(String);

impl Drop for ReleasedPins {
    fn drop(&mut self) {
        let mut table = pin_table().lock();
        if table.get(&self.0).is_some_and(|entry| entry.count == 0) {
            table.remove(&self.0);
        }
    }
}

/// Whether `handle.release` arrived for `handle` while core objects pin it: it closes when the last
/// pin drops.
pub(crate) fn release_pending(handle: &str) -> bool {
    pin_table()
        .lock()
        .get(handle)
        .is_some_and(|entry| entry.release_pending)
}

/// The pins held on `handle`.
pub(crate) fn pin_count(handle: &str) -> usize {
    pin_table()
        .lock()
        .get(handle)
        .map_or(0, |entry| entry.count)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invoke(op: &str, payload: serde_json::Value) -> serde_json::Value {
        let out: serde_json::Value =
            serde_json::from_str(&super::super::ish_invoke_json(op, &payload.to_string())).unwrap();
        assert_eq!(out["ok"], true, "{op}: {out}");
        out["data"].clone()
    }

    fn new_context() -> String {
        invoke("context.create", serde_json::json!({}))["handle"]
            .as_str()
            .unwrap()
            .to_string()
    }

    struct NoHandlers;
    impl super::super::host_ops::HostCall for NoHandlers {
        fn call(&self, _: &str, _: &serde_json::Value) -> Result<serde_json::Value, String> {
            Ok(serde_json::Value::Bool(true))
        }
    }

    /// Closing a sandbox whose command left a process that cannot be ended closes it and names the process in
    /// the response's `warnings`, the member the schema gives it; a close that ends everything has none.
    #[test]
    fn closing_a_sandbox_names_the_processes_it_could_not_end() {
        let shell = crate::caps::shell::resolve_shell();
        if !(shell.is_file() && shell.to_string_lossy().contains("bash")) {
            assert!(std::env::var_os("CI").is_none(), "bash is missing");
            return;
        }
        for refused in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = crate::caps::jobs::JobsConfig::new(dir.path().join("jobs"), false);
            cfg.cache_dir = Some(dir.path().join("cache"));
            if refused {
                cfg.test_hooks
                    .supervisor_env
                    .push(("ISH_SUPERVISOR_TEST_END_REFUSED".into(), "1".into()));
            }
            let jobs = crate::caps::jobs::JobController::new(cfg);
            let sandbox = crate::sandbox::LocalSandbox::new(&dir.path().to_string_lossy())
                .with_job_controller(jobs.clone());
            let out = dir.path().join("c1.out");
            let request = crate::caps::jobs::CallRequest::bash(
                "c1",
                // Windows: the job's process is `sleep` itself once the shell's fork has started it.
                "sleep 7791 > /dev/null 2>&1 & sleep 1",
                shell.clone(),
                dir.path(),
                out,
            );
            let started = super::super::run_on_shared_ffi_runtime(jobs.run_call(request))
                .unwrap()
                .unwrap();
            let procs = started.jobs[0].procs.clone();
            let registry = UniversalHandleRegistry::default();
            registry.sandboxes.insert("sb_left".into(), sandbox.into());
            let response = close_handle_now(&registry, "sb_left");
            let alive: Vec<u32> = procs
                .iter()
                .filter(|(pid, start)| crate::caps::jobs::procid::may_be_alive(*pid, *start))
                .map(|(pid, _)| *pid)
                .collect();
            for (pid, start) in &procs {
                #[cfg(unix)]
                let _ = crate::caps::jobs::procid::signal_if_same(*pid, *start, 9);
                #[cfg(windows)]
                let _ = crate::caps::jobs::procid::terminate_if_same(*pid, *start);
            }
            let response = response.unwrap();
            assert_eq!(response["closed"], true);
            if refused {
                assert!(!alive.is_empty());
                let warnings = response["warnings"].as_array().unwrap();
                assert_eq!(warnings.len(), 1, "{response}");
                assert_eq!(warnings[0]["code"], "cleanup_incomplete");
                let message = warnings[0]["message"].as_str().unwrap();
                for pid in alive {
                    assert!(message.contains(&pid.to_string()), "{message} names {pid}");
                }
                assert_eq!(warnings[0].as_object().unwrap().len(), 2);
            } else {
                assert_eq!(response, serde_json::json!({"closed": true}));
            }
        }
    }

    /// Commands that leave processes running and say `started`, and how many of them the supervisor knows then. One
    /// names in `apart` the process that has a session of its own.
    #[cfg(windows)]
    const LEAVE_SOME: [(&str, usize); 1] =
        [("start /b ping -n 300 127.0.0.1 > held & echo started", 1)];
    #[cfg(unix)]
    const LEAVE_SOME: [(&str, usize); 2] = [
        // Its parent, the shell, ends with the command: macOS then knows only the one in the shell's session.
        (
            "sleep 300 > /dev/null 2>&1 &
            perl -e 'use POSIX; setsid(); open F, \">apart\"; print F $$; close F; exec \"sleep\", \"300\"' > /dev/null 2>&1 &
            until test -s apart; do sleep 0.05; done; echo started",
            if cfg!(target_os = "macos") { 1 } else { 2 },
        ),
        // Its parent lives on in the shell's session, so every system knows it.
        (
            "sleep 300 > /dev/null 2>&1 &
            perl -e 'use POSIX; if (fork) { wait; exit } setsid(); open F, \">apart\"; print F $$; close F; exec \"sleep\", \"300\"' > /dev/null 2>&1 &
            until test -s apart; do sleep 0.05; done; echo started",
            3,
        ),
    ];

    /// Ends what the commands of a test left running, however the test ends.
    struct EndsAll {
        jobs: crate::caps::jobs::JobController,
        apart: std::path::PathBuf,
        known: Vec<(u32, u64)>,
    }

    impl Drop for EndsAll {
        fn drop(&mut self) {
            use crate::caps::jobs::procid;
            let mut all = std::mem::take(&mut self.known);
            all.extend(self.jobs.jobs_now().into_iter().flat_map(|job| job.procs));
            let apart = std::fs::read_to_string(&self.apart).unwrap_or_default();
            let apart = apart.trim().parse().ok();
            all.extend(apart.and_then(|pid| Some((pid, procid::start_time(pid)?))));
            for (pid, start) in all {
                #[cfg(unix)]
                let _ = procid::signal_if_same(pid, start, 9);
                #[cfg(windows)]
                let _ = procid::terminate_if_same(pid, start);
            }
        }
    }

    /// `Sandbox.execute` leaves its background processes to the sandbox, as `Sandbox.bash` does: the close ends
    /// them, one that left the command's session included, and names those it could not end.
    #[test]
    fn closing_a_sandbox_ends_what_execute_left_running() {
        for (command, known) in LEAVE_SOME {
            for refused in [true, false] {
                closes_what_execute_left(command, known, refused);
            }
        }
    }

    fn closes_what_execute_left(command: &str, known: usize, refused: bool) {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::caps::jobs::JobsConfig::new(dir.path().join("jobs"), false);
        cfg.cache_dir = Some(dir.path().join("cache"));
        if refused {
            cfg.test_hooks
                .supervisor_env
                .push(("ISH_SUPERVISOR_TEST_END_REFUSED".into(), "1".into()));
        }
        let jobs = crate::caps::jobs::JobController::new(cfg);
        let mut left = EndsAll {
            jobs: jobs.clone(),
            apart: dir.path().join("apart"),
            known: Vec::new(),
        };
        let sandbox = crate::sandbox::LocalSandbox::new(&dir.path().to_string_lossy())
            .with_job_controller(jobs.clone());
        let registry = UniversalHandleRegistry::default();
        registry
            .sandboxes
            .insert("sb_execute".into(), sandbox.into());
        let payload = serde_json::json!({"handle": "sb_execute", "command": command});
        let said = super::super::sandbox_fs::dispatch("sandbox.execute", &payload, &registry)
            .unwrap()
            .unwrap();
        assert_eq!(said["output"], "started\n[exit_code: 0]", "{said}");
        left.known = super::super::run_on_shared_ffi_runtime(async {
            jobs.jobs()
                .await
                .into_iter()
                .flat_map(|j| j.procs)
                .collect()
        })
        .unwrap();
        assert!(left.known.len() >= known, "{:?}: {command}", left.known);
        let response = close_handle_now(&registry, "sb_execute").unwrap();
        let alive: Vec<u32> = left
            .known
            .iter()
            .filter(|(pid, start)| crate::caps::jobs::procid::may_be_alive(*pid, *start))
            .map(|(pid, _)| *pid)
            .collect();
        if refused {
            assert_eq!(alive.len(), left.known.len());
            assert_eq!(response["warnings"][0]["code"], "cleanup_incomplete");
            let message = response["warnings"][0]["message"].as_str().unwrap();
            for pid in alive {
                assert!(message.contains(&pid.to_string()), "{message} names {pid}");
            }
        } else {
            assert!(alive.is_empty(), "{alive:?} outlived the close");
            assert_eq!(response, serde_json::json!({"closed": true}));
        }
    }

    /// A close does not wait for a command that `execute` still runs: it ends it, and the call returns its exit code.
    #[test]
    fn closing_a_sandbox_stops_a_running_execute() {
        let dir = tempfile::tempdir().unwrap();
        let registry = std::sync::Arc::new(UniversalHandleRegistry::default());
        let sandbox = crate::sandbox::LocalSandbox::new(&dir.path().to_string_lossy());
        registry.sandboxes.insert("sb_busy".into(), sandbox.into());
        #[cfg(unix)]
        let command = "echo up > up; sleep 60";
        #[cfg(windows)]
        let command = "echo up > up & ping -n 60 127.0.0.1 > held";
        let running = {
            let registry = registry.clone();
            std::thread::spawn(move || {
                let payload =
                    serde_json::json!({"handle": "sb_busy", "command": command, "timeout": 60});
                super::super::sandbox_fs::dispatch("sandbox.execute", &payload, &registry).unwrap()
            })
        };
        let began = std::time::Instant::now();
        while !dir.path().join("up").exists() {
            assert!(began.elapsed().as_secs() < 30, "the command never started");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let response = close_handle_now(&registry, "sb_busy").unwrap();
        assert_eq!(response, serde_json::json!({"closed": true}));
        let said = running.join().unwrap();
        assert!(began.elapsed().as_secs() < 50, "{:?}", began.elapsed());
        let said = said.unwrap();
        let output = said["output"].as_str().unwrap();
        assert!(
            output.starts_with("[exit_code: ") && output != "[exit_code: 0]",
            "{said}"
        );
    }

    /// A release is what a finalizer calls: it does not wait for the processes of a sandbox to end, however
    /// long the job supervisor takes, and they still end.
    #[test]
    fn releasing_a_sandbox_does_not_wait_for_its_processes_to_end() {
        let shell = crate::caps::shell::resolve_shell();
        if !(shell.is_file() && shell.to_string_lossy().contains("bash")) {
            assert!(std::env::var_os("CI").is_none(), "bash is missing");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::caps::jobs::JobsConfig::new(dir.path().join("jobs"), false);
        cfg.cache_dir = Some(dir.path().join("cache"));
        let slow = std::time::Duration::from_secs(3);
        cfg.test_hooks.supervisor_env.push((
            "ISH_SUPERVISOR_TEST_REPLY_DELAY_MS".into(),
            slow.as_millis().to_string(),
        ));
        let jobs = crate::caps::jobs::JobController::new(cfg);
        let sandbox = crate::sandbox::LocalSandbox::new(&dir.path().to_string_lossy())
            .with_job_controller(jobs.clone());
        let request = crate::caps::jobs::CallRequest::bash(
            "c1",
            "sleep 7793 > /dev/null 2>&1 & sleep 1",
            shell.clone(),
            dir.path(),
            dir.path().join("c1.out"),
        );
        let started = super::super::run_on_shared_ffi_runtime(jobs.run_call(request))
            .unwrap()
            .unwrap();
        let procs = started.jobs[0].procs.clone();
        let handle = "sb_released_slow";
        global_registry()
            .sandboxes
            .insert(handle.into(), sandbox.into());
        let began = std::time::Instant::now();
        let response = invoke("handle.release", serde_json::json!({ "handle": handle }));
        let took = began.elapsed();
        assert_eq!(response["closed"], true);
        assert!(took < slow, "the release took {took:?}");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while global_registry().sandboxes.contains_key(handle)
            || procs
                .iter()
                .any(|(pid, start)| crate::caps::jobs::procid::start_time(*pid) == Some(*start))
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the released sandbox's processes never ended: {procs:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn a_released_handle_is_gone_before_its_close_time_work_runs() {
        // The close-time work runs on a thread of its own; the handle must not wait for it.
        let opened = invoke("persistence.resolve", serde_json::json!({}));
        let handle = opened["handle"].as_str().unwrap().to_string();
        let close = detach(global_registry(), &handle).expect("an open store");
        assert!(detach(global_registry(), &handle).is_none());
        let request = serde_json::json!({"handle": handle}).to_string();
        let used: serde_json::Value = serde_json::from_str(&super::super::ish_invoke_json(
            "persistence.resolve",
            &request,
        ))
        .unwrap();
        assert_eq!(used["ok"], false, "{used}");
        let closed = invoke("handle.close", serde_json::json!({"handle": handle}));
        assert_eq!(closed["closed"], false, "{closed}");
        close();
    }

    /// Whether `handle` can still be found: the lookup its kind's operations make.
    fn is_findable(handle: &str) -> bool {
        let reg = global_registry();
        let answers = |op: &str, member: &str| {
            let request = serde_json::json!({ member: handle }).to_string();
            let out: serde_json::Value =
                serde_json::from_str(&super::super::ish_invoke_json(op, &request)).unwrap();
            out["ok"] == true
        };
        let Some(kind) = handle_kind(handle) else {
            assert!(handle.starts_with("http_server_"), "{handle}");
            return answers("http_server.address", "handle");
        };
        match kind {
            HandleKind::Sandbox => reg.sandboxes.contains_key(handle),
            HandleKind::ObjectTable => reg.object_tables.contains_key(handle),
            HandleKind::BlobTable => reg.blob_tables.contains_key(handle),
            HandleKind::EventBus => reg.event_buses.contains_key(handle),
            HandleKind::EventSubscription => reg.event_subscriptions.contains_key(handle),
            HandleKind::Mailbox => {
                reg.mailboxes.contains_key(handle) || reg.durable_mailboxes.contains_key(handle)
            }
            HandleKind::Permissions => reg.permissions.contains_key(handle),
            HandleKind::DataPlanePolicy => reg.data_plane_policies.contains_key(handle),
            HandleKind::Masker => reg.maskers.contains_key(handle),
            HandleKind::Persistence => reg.persistence.contains_key(handle),
            HandleKind::ApprovalSession => reg.approval_sessions.contains_key(handle),
            HandleKind::WorkflowStore => reg.workflow_stores.contains_key(handle),
            HandleKind::WorkflowPositions => reg.workflow_positions.contains_key(handle),
            HandleKind::RunnerRegisters => reg.runner_registers.contains_key(handle),
            HandleKind::WorkflowGraph => reg.workflow_graphs.contains_key(handle),
            HandleKind::McpServer => reg.mcp_servers.contains_key(handle),
            HandleKind::Context => reg.contexts.contains_key(handle),
            HandleKind::DocumentIndex => reg.document_indexes.contains_key(handle),
            HandleKind::Memory => reg.memories.contains_key(handle),
            HandleKind::Bm25 => reg.bm25.contains_key(handle),
            HandleKind::Scratchpad => reg.scratchpads.contains_key(handle),
            HandleKind::Skills => reg.skills.contains_key(handle),
            HandleKind::AgentsMd => reg.agents_md.contains_key(handle),
            HandleKind::Plan => reg.plans.contains_key(handle),
            HandleKind::CycleDetector => reg.cycle_detectors.contains_key(handle),
            HandleKind::Metrics => reg.metrics.contains_key(handle),
            HandleKind::OTelExporter => reg.otel_exporters.contains_key(handle),
            HandleKind::Guardrail => reg.guardrails.contains_key(handle),
            HandleKind::AsyncJobs => reg.async_jobs.contains_key(handle),
            HandleKind::AsyncFleet => reg.async_fleets.contains_key(handle),
            HandleKind::SandboxBackend => reg.sandbox_backends.contains_key(handle),
            HandleKind::A2A => reg.a2a_logs.contains_key(handle),
            HandleKind::AguiStream => reg.agui_streams.contains_key(handle),
            HandleKind::McpClient => reg.mcp_clients.contains_key(handle),
            HandleKind::EvalRun => reg.eval_runs.contains_key(handle),
            HandleKind::AgentStream => !super::super::stream::streams_in(
                &serde_json::json!({ "stream_handle": handle }).to_string(),
            )
            .is_empty(),
            HandleKind::ControlPlane => answers("control_plane.status", "handle"),
            HandleKind::Session if handle.starts_with(super::super::sessions::EVENTS_PREFIX) => {
                super::super::sessions::cursor_live(handle)
            }
            HandleKind::Session if handle.starts_with(super::super::sessions::HTTP_PREFIX) => {
                answers("session.http.address", "handle")
            }
            HandleKind::Session => answers("session.config", "handle"),
            HandleKind::AgentHost => super::super::agent_host::named(
                &serde_json::json!({ super::super::agent_host::REQUEST_MEMBER: handle }),
            )
            .is_ok(),
        }
    }

    /// One handle of every kind: once `handle.release` answered, it cannot be found, and a second release or a
    /// close closes nothing, whatever close-time work is still to run.
    #[test]
    fn a_released_handle_of_every_kind_is_gone_when_the_release_answers() {
        let Some(python) = super::super::test_python::python_for(
            "a_released_handle_of_every_kind_is_gone_when_the_release_answers",
        ) else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let made = |op: &str, payload: serde_json::Value| -> String {
            let out = invoke(op, payload);
            out["handle"]
                .as_str()
                .or_else(|| out["run_handle"].as_str())
                .or_else(|| out["stream"].as_str())
                .or_else(|| out["subscription"].as_str())
                .unwrap_or_else(|| panic!("{op} gave no handle: {out}"))
                .to_string()
        };
        let empty = |op: &str| made(op, serde_json::json!({}));

        let wal = made(
            "persistence.create",
            serde_json::json!({"path": path("s.db")}),
        );
        let approvals = made(
            "persistence.create",
            serde_json::json!({"path": path("a.db")}),
        );
        let snapshot = serde_json::json!({"snapshot_id": "snap", "trace_id": "tr", "status": "pending_approval",
            "step_index": 0, "history_json": "[]",
            "pending_actions_json": "[{\"id\":\"call_1\",\"name\":\"write\",\"arguments\":{}}]"});
        global_registry()
            .persistence
            .get(&approvals)
            .unwrap()
            .save_snapshot("snap", &snapshot.to_string(), 1.0)
            .unwrap();
        let start_session = || {
            made(
                "session.start",
                serde_json::json!({"agent": {"name": "a", "instructions": "i", "persistence_handle": wal,
                "model_config": {"provider": "openai_chat", "name": "fixture",
                    "base_url": "http://127.0.0.1:1/v1", "api_key": "fixture"}}}),
            )
        };
        let session = start_session();
        // The event stream is of a session of its own: a stream keeps its session held.
        let logged = start_session();
        let workflow_store = "workflow_store_every_kind".to_string();
        global_registry().workflow_stores.insert(
            workflow_store.clone(),
            Arc::new(crate::persistence::SqliteWalLogger::in_memory().unwrap()),
        );
        let agent_server = super::super::http_listener::open(
            &serde_json::json!({"handlers": ["run"]}),
            super::super::http_listener::Callbacks::new(
                Arc::new(NoHandlers),
                true,
                Box::new(|| {}),
            ),
        )
        .unwrap()["handle"]
            .as_str()
            .unwrap()
            .to_string();
        let fleet = super::super::async_fleet::open_fleet(
            global_registry(),
            &serde_json::json!({}),
            Arc::new(NoHandlers),
            Box::new(|| {}),
        )
        .unwrap()["handle"]
            .as_str()
            .unwrap()
            .to_string();
        let sandbox_backend = super::super::host_sandbox::open(
            global_registry(),
            &serde_json::json!({"functions": ["execute", "upload_files", "download_files"]}),
            Arc::new(NoHandlers),
            Box::new(|| {}),
        )
        .unwrap()["handle"]
            .as_str()
            .unwrap()
            .to_string();
        let bus = empty("events.create");
        unsafe extern "C" fn ignores(
            _: u64,
            _: *const std::ffi::c_char,
            _: *const std::ffi::c_char,
            _: *mut std::ffi::c_void,
        ) {
        }
        let agent_host = super::super::agent_host::open(&serde_json::json!({}), ignores, 0, 0)
            .unwrap()["handle"]
            .as_str()
            .unwrap()
            .to_string();

        let handles = [
            made("sandbox.create", serde_json::json!({"root_dir": path("")})),
            empty("data.object.create"),
            empty("data.blob.create"),
            made(
                "events.subscribe",
                serde_json::json!({"handle": bus, "pattern": "a.*"}),
            ),
            bus,
            empty("events.mailbox.create"),
            empty("permissions.create"),
            empty("data_policy.create"),
            empty("security.masker.create"),
            made(
                "approval.resume.session.begin",
                serde_json::json!({"persistence_handle": approvals, "snapshot_id": "snap", "approved": true}),
            ),
            workflow_store,
            empty("workflow.positions.create"),
            empty("runner.registers.create"),
            empty("workflow.graph.create"),
            empty("mcp.server.create"),
            empty("context.create"),
            made(
                "document_index.create",
                serde_json::json!({"source": "text"}),
            ),
            empty("memory.create"),
            empty("bm25.create"),
            empty("scratchpad.create"),
            empty("skills.create"),
            empty("agents_md.create"),
            empty("plan.create"),
            empty("cycle_detector.create"),
            empty("metrics.create"),
            empty("otel.exporter.create"),
            empty("guardrail.create"),
            empty("async_jobs.create"),
            fleet,
            sandbox_backend,
            empty("a2a.create"),
            empty("agui.stream.create"),
            made(
                "mcp.transport.start_stdio",
                serde_json::json!({"command": super::super::test_python::mcp_fixture_command(&python), "timeout": 10}),
            ),
            made(
                "eval.run.prepare",
                serde_json::json!({"cases": [{"input": "x"}]}),
            ),
            empty("agent.stream.open"),
            empty("control_plane.start"),
            agent_host,
            made("session.events", serde_json::json!({"handle": logged})),
            made(
                "session.serve_http",
                serde_json::json!({"agent": {"name": "a", "instructions": "i", "persistence_handle": wal,
                "model_config": {"provider": "openai_chat", "name": "fixture",
                    "base_url": "http://127.0.0.1:1/v1", "api_key": "fixture"}}}),
            ),
            session,
            agent_server,
            // Last: the handles above name it.
            approvals,
            wal,
        ];
        let kinds: std::collections::HashSet<_> = handles
            .iter()
            .filter_map(|handle| handle_kind(handle))
            .map(|kind| std::mem::discriminant(&kind))
            .collect();
        assert_eq!(
            kinds.len(),
            HandleKind::AgentHost as usize + 1,
            "a kind has no handle here"
        );

        for handle in &handles {
            // The close-time work, if any runs apart from the release, is held until the looks are done.
            let (go, gone) = std::sync::mpsc::channel::<()>();
            let gone = ParkingMutex::new(gone);
            crate::ffi::test_pause::set("release.close_begins", handle, move || {
                let _ = gone.lock().recv_timeout(std::time::Duration::from_secs(20));
            });
            let request = serde_json::json!({ "handle": handle });
            assert!(is_findable(handle), "{handle} was never open");
            let first = invoke("handle.release", request.clone())["closed"].clone();
            let findable = is_findable(handle);
            let second = invoke("handle.release", request.clone())["closed"].clone();
            let closed = invoke("handle.close", request)["closed"].clone();
            drop(go);
            crate::ffi::test_pause::clear(handle);
            // A handle a core object still holds (the stores, the session with its HTTP server) is released, and
            // closed by its last pin.
            if pin_count(handle) == 0 {
                assert_eq!(first, true, "{handle}");
                assert!(!findable, "{handle} was found after its release");
            }
            assert_eq!(second, false, "{handle}");
            assert_eq!(closed, false, "{handle}");
        }
        invoke("handle.close", serde_json::json!({"handle": logged}));
    }

    /// A closed HTTP server is in no relation of handles any more, as a closed handle of any other kind.
    #[test]
    fn a_closed_http_server_is_forgotten() {
        forgotten_by("handle.close");
    }

    #[test]
    fn a_released_http_server_is_forgotten() {
        forgotten_by("handle.release");
    }

    /// `operation` ends an open server and what the server uses.
    fn forgotten_by(operation: &str) {
        use super::super::{http_listener, uses};
        let opened = http_listener::open(
            &serde_json::json!({"handlers": ["run"]}),
            http_listener::Callbacks::new(Arc::new(NoHandlers), true, Box::new(|| {})),
        )
        .unwrap();
        let server = [opened["handle"].as_str().unwrap().to_string()];
        let host = (8_800_101, operation.len());
        let served = format!("a handle the server of {operation} uses");
        uses::serves(host, vec![served.clone()]);
        uses::record(&[served], &opened.to_string());
        assert!(uses::needed(&server, host));
        invoke(operation, serde_json::json!({"handle": server[0]}));
        assert!(!uses::needed(&server, host));
        uses::served(host);
    }

    /// A released handle a call holds stays open for it; releasing or closing it again closes
    /// nothing, and it closes with the last pin.
    #[test]
    fn a_released_handle_a_call_holds_is_not_closed_again() {
        let context = new_context();
        let held = Pins::of(&serde_json::json!({"context_handle": context}));
        let request = serde_json::json!({ "handle": context });
        for op in ["handle.release", "handle.release", "handle.close"] {
            assert_eq!(invoke(op, request.clone())["closed"], false, "{op}");
        }
        invoke("context.list", request.clone());
        drop(held);
        assert!(!global_registry().contexts.contains_key(&context));
    }

    #[test]
    fn a_released_handle_closes_once_when_its_last_pin_drops() {
        // A fleet's close-time work (its `on_close`) is observable: it must run exactly once.
        let closed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = closed.clone();
        let opened = super::super::async_fleet::open_fleet(
            global_registry(),
            &serde_json::json!({}),
            Arc::new(NoHandlers),
            Box::new(move || {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }),
        )
        .unwrap();
        let fleet = opened["handle"].as_str().unwrap().to_string();
        let first = Pins::of(&serde_json::json!({"tools": [{"base_payload": {"handle": fleet}}]}));
        let second = Pins::of(&serde_json::json!({"handle": fleet}));
        assert_eq!(first.ids(), std::slice::from_ref(&fleet));
        assert_eq!(pin_count(&fleet), 2);
        assert_eq!(
            invoke("handle.release", serde_json::json!({"handle": fleet}))["closed"],
            false
        );
        assert!(global_registry().async_fleets.contains_key(&fleet));
        drop(first);
        assert!(global_registry().async_fleets.contains_key(&fleet));
        drop(second);
        assert!(!global_registry().async_fleets.contains_key(&fleet));
        assert_eq!(pin_count(&fleet), 0);
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while closed.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "on_close never ran");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // Released and closed: nothing runs again.
        assert_eq!(
            invoke("handle.release", serde_json::json!({"handle": fleet}))["closed"],
            false
        );
        assert_eq!(
            invoke("handle.close", serde_json::json!({"handle": fleet}))["closed"],
            false
        );
        std::thread::sleep(std::time::Duration::from_millis(30));
        assert_eq!(closed.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn an_eval_run_keeps_its_persistence_handle_after_its_release() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("eval.db");
        let wal = invoke(
            "persistence.create",
            serde_json::json!({"path": path.to_str().unwrap()}),
        )["handle"]
            .as_str()
            .unwrap()
            .to_string();
        let prepared = invoke(
            "eval.run.prepare",
            serde_json::json!({"cases": [{"id": "a", "input": "x"}], "handle": wal, "run_id": "release-run"}),
        );
        let run = prepared["run_handle"].as_str().unwrap().to_string();
        // Another caller's reaper holds the state of every run for a moment, this one's beyond its end here.
        let read = global_registry().eval_runs.get(&run).unwrap().clone();
        // The Persistence object is collected while the run goes on.
        assert_eq!(
            invoke("handle.release", serde_json::json!({"handle": wal}))["closed"],
            false
        );
        invoke(
            "eval.run.record_case",
            serde_json::json!({"run_handle": run, "agent_result": {"content": "x", "history": []}}),
        );
        let finished = invoke("eval.run.finish", serde_json::json!({"run_handle": run}));
        assert_eq!(finished["finished"], true, "{finished}");
        // The run ended: its pin dropped and the released handle closed.
        assert!(!global_registry().persistence.contains_key(&wal));
        assert_eq!(pin_count(&wal), 0);
        drop(read);
    }

    /// A run released after its store: the run's claim is released in the store before the store closes.
    #[test]
    fn a_released_eval_run_releases_its_claim_before_its_released_store_closes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("eval.db");
        let open = || {
            invoke(
                "persistence.create",
                serde_json::json!({"path": path.to_str().unwrap()}),
            )["handle"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let wal = open();
        let prepared = invoke(
            "eval.run.prepare",
            serde_json::json!({"cases": [{"id": "a", "input": "x"}], "handle": wal, "run_id": "store-first"}),
        );
        assert_eq!(
            invoke("handle.release", serde_json::json!({"handle": wal}))["closed"],
            false
        );
        invoke(
            "handle.release",
            serde_json::json!({"handle": prepared["run_handle"]}),
        );
        // Both close on a thread of the release's own, the store after the claim.
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while global_registry().persistence.contains_key(&wal) {
            assert!(Instant::now() < deadline, "the released store never closed");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // The store itself is asked: a claim left in it would be in progress for any other process.
        let again = open();
        let logger = global_registry().persistence.get(&again).unwrap().clone();
        logger
            .claim_eval_run("store-first", 0.0)
            .expect("the claim was released in the store");
        invoke("handle.close", serde_json::json!({"handle": again}));
    }

    /// `handle.release` answers `closed: false` for an id that is not open, of every kind, the ones
    /// whose close runs on a thread of its own included.
    #[test]
    fn releasing_an_unknown_handle_of_any_kind_answers_not_closed() {
        for unknown in [
            format!("{}0000", super::super::sessions::SESSION_PREFIX),
            format!("{}0000", super::super::sessions::EVENTS_PREFIX),
            format!("{}0000", super::super::sessions::HTTP_PREFIX),
            "mcp_client_0000".to_string(),
            format!("{}0000", super::super::control_plane::HANDLE_PREFIX),
            "http_server_0000".to_string(),
            "wal_0000".to_string(),
            "evalrun_0000".to_string(),
            "context_0000".to_string(),
        ] {
            assert_eq!(
                invoke("handle.release", serde_json::json!({"handle": unknown}))["closed"],
                false,
                "{unknown}"
            );
        }
        // A persistence handle released by its finalizer still closes (on a thread of its own).
        let dir = tempfile::tempdir().unwrap();
        let wal = invoke(
            "persistence.create",
            serde_json::json!({"path": dir.path().join("released.db").to_str().unwrap()}),
        )["handle"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            invoke("handle.release", serde_json::json!({"handle": wal}))["closed"],
            true
        );
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while global_registry().persistence.contains_key(&wal) {
            assert!(
                Instant::now() < deadline,
                "the released handle never closed"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// The last pin of a released handle dropped on a runtime worker closes it off the worker; when
    /// no thread can be started for that, it closes all the same instead of staying open.
    #[test]
    fn a_released_handle_closes_when_its_last_pin_drops_on_a_worker_without_a_thread() {
        let context = new_context();
        let pins = Pins::of(&serde_json::json!({"context_handle": context}));
        assert_eq!(
            invoke("handle.release", serde_json::json!({"handle": context}))["closed"],
            false
        );
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async move {
            REFUSE_THREADS.with(|refuse| refuse.set(true));
            drop(pins);
            REFUSE_THREADS.with(|refuse| refuse.set(false));
        });
        assert!(!global_registry().contexts.contains_key(&context));
        assert_eq!(pin_count(&context), 0);
    }

    /// A waiter on a handle's pins is told when a pin drops and when a release starts to wait.
    #[test]
    fn the_notice_of_a_handles_pins_tells_of_a_dropped_pin_and_of_a_waiting_release() {
        use futures::FutureExt;
        let context = new_context();
        let first = Pins::of(&serde_json::json!({"context_handle": context}));
        let second = Pins::of(&serde_json::json!({"context_handle": context}));
        let watch = watch_pins(&context);
        let mut told = Box::pin(watch.changed().notified());
        told.as_mut().enable();
        assert!(told.as_mut().now_or_never().is_none());
        drop(first);
        assert!(told.as_mut().now_or_never().is_some(), "a pin dropped");
        let mut told = Box::pin(watch.changed().notified());
        told.as_mut().enable();
        assert_eq!(
            invoke("handle.release", serde_json::json!({"handle": context}))["closed"],
            false
        );
        assert!(told.as_mut().now_or_never().is_some(), "a release waits");
        drop(second);
        assert_eq!(pin_count(&context), 0);
    }

    #[test]
    fn an_explicit_close_of_a_pinned_handle_closes_at_once() {
        let context = new_context();
        let pins = Pins::of(&serde_json::json!({"context_handle": context}));
        assert_eq!(
            invoke("handle.close", serde_json::json!({"handle": context}))["closed"],
            true
        );
        assert!(!global_registry().contexts.contains_key(&context));
        // A release that was pending is void after the close; the pin drops without closing again.
        let context = new_context();
        let pinned = Pins::of(&serde_json::json!({"context_handle": context}));
        invoke("handle.release", serde_json::json!({"handle": context}));
        invoke("handle.close", serde_json::json!({"handle": context}));
        drop(pinned);
        drop(pins);
        assert_eq!(pin_count(&context), 0);
        assert!(!global_registry().contexts.contains_key(&context));
    }

    #[test]
    fn an_unpinned_release_closes_at_once_and_streams_are_never_pinned() {
        let context = new_context();
        assert_eq!(
            invoke("handle.release", serde_json::json!({"handle": context}))["closed"],
            true
        );
        assert!(!global_registry().contexts.contains_key(&context));
        let stream = invoke("agent.stream.open", serde_json::json!({}))["stream"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(Pins::of(&serde_json::json!({"stream_handle": stream}))
            .ids()
            .is_empty());
        assert_eq!(
            invoke("handle.release", serde_json::json!({"handle": stream}))["closed"],
            true
        );
    }

    #[test]
    fn concurrent_pins_and_releases_leave_nothing_behind() {
        let contexts: Vec<String> = (0..32).map(|_| new_context()).collect();
        let threads: Vec<_> = (0..8)
            .map(|worker| {
                let contexts = contexts.clone();
                std::thread::spawn(move || {
                    for round in 0..200 {
                        let id = &contexts[(worker * 7 + round) % contexts.len()];
                        let pins =
                            Pins::of(&serde_json::json!({"a": id, "b": [id], "c": {"d": id}}));
                        if round % 5 == worker % 5 {
                            invoke("handle.release", serde_json::json!({"handle": id}));
                        }
                        std::thread::yield_now();
                        drop(pins);
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        for id in &contexts {
            assert_eq!(pin_count(id), 0, "{id}");
            invoke("handle.release", serde_json::json!({"handle": id}));
            assert!(!global_registry().contexts.contains_key(id), "{id}");
            assert!(!pin_table().lock().contains_key(id), "{id}");
        }
    }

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
            ("sandbox_backend_1", HandleKind::SandboxBackend),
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

    /// A store backed by a host connector whose every request first runs `probe`.
    struct ProbeConnector {
        inner: crate::persistence::InMemoryStorageConnector,
        probe: Box<dyn Fn() -> Result<(), String> + Send + Sync>,
    }

    impl crate::persistence::StorageConnector for ProbeConnector {
        fn get(&self, c: &str, k: &str) -> Result<Option<serde_json::Value>, String> {
            (self.probe)()?;
            self.inner.get(c, k)
        }
        fn put(&self, c: &str, k: &str, r: serde_json::Value) -> Result<(), String> {
            (self.probe)()?;
            self.inner.put(c, k, r)
        }
        fn put_if(
            &self,
            c: &str,
            k: &str,
            r: serde_json::Value,
            e: Option<u64>,
        ) -> Result<bool, String> {
            (self.probe)()?;
            self.inner.put_if(c, k, r, e)
        }
        fn query(
            &self,
            c: &str,
            f: &std::collections::BTreeMap<String, serde_json::Value>,
            o: Option<&str>,
            d: bool,
            l: Option<usize>,
        ) -> Result<Vec<serde_json::Value>, String> {
            (self.probe)()?;
            self.inner.query(c, f, o, d, l)
        }
        fn delete(&self, c: &str, k: &str) -> Result<bool, String> {
            (self.probe)()?;
            self.inner.delete(c, k)
        }
    }

    /// Whether a guard of the global store map is held across the store call this runs in: a
    /// writer of the part of the map that holds `handle` (what opening or closing a store there
    /// is) does not get in while the call lasts.
    fn store_map_is_held(handle: &str) -> bool {
        let handle = handle.to_owned();
        map_is_held(move || global_registry().persistence.write_through(&handle))
    }

    /// Whether a guard of a map is held across the call this runs in: `write` (a writer of the
    /// part of the map in question) does not get in while the call lasts.
    fn map_is_held(write: impl FnOnce() + Send + 'static) -> bool {
        let (in_tx, in_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            write();
            let _ = in_tx.send(());
        });
        in_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .is_err()
    }

    /// A connector-backed store in the global registry with one write waiting for its flush.
    fn connector_store(probe: impl Fn() -> Result<(), String> + Send + Sync + 'static) -> String {
        store_on(probe_connector(probe))
    }

    fn probe_connector(
        probe: impl Fn() -> Result<(), String> + Send + Sync + 'static,
    ) -> Arc<ProbeConnector> {
        Arc::new(ProbeConnector {
            inner: Default::default(),
            probe: Box::new(probe),
        })
    }

    fn store_on(connector: Arc<ProbeConnector>) -> String {
        use crate::persistence::{LogOperation, OverflowPolicy, WalMode};
        let handle = format!("wal_{}", uuid::Uuid::new_v4().simple());
        let logger =
            SqliteWalLogger::from_connector(connector, WalMode::Tiered, 64, OverflowPolicy::Reject);
        logger
            .push_op(LogOperation::StartTrace {
                trace_id: "t".into(),
                agent_name: "a".into(),
                input_prompt: "p".into(),
                start_time: 0.0,
            })
            .unwrap();
        global_registry().persistence.insert(handle.clone(), logger);
        handle
    }

    /// Closing a store flushes it with no guard of the store map held: a host connector that
    /// opens or closes a store meanwhile does not wait for the close.
    #[test]
    fn closing_a_store_flushes_it_outside_the_store_map_lock() {
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        let seen_tx = ParkingMutex::new(seen_tx);
        let handle_slot = Arc::new(OnceLock::<String>::new());
        let probed = handle_slot.clone();
        let handle = connector_store(move || {
            let handle = probed.get().expect("the store's handle");
            let _ = seen_tx.lock().send(store_map_is_held(handle));
            Ok(())
        });
        handle_slot.set(handle.clone()).unwrap();
        assert_eq!(
            invoke("handle.close", serde_json::json!({"handle": handle}))["closed"],
            true
        );
        let locked = seen_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the close never flushed through the connector");
        assert!(!locked, "the store map was locked during the flush");
        assert!(!global_registry().persistence.contains_key(&handle));
    }

    /// The last pin of a released connector-backed store dropped on a host thread (a call that
    /// returns to the host) does not flush there: the host answers the flush once that call
    /// returned, and the store closes.
    #[test]
    fn a_released_connector_store_flushes_off_the_thread_that_dropped_its_last_pin() {
        // The host thread (this test's thread) answers storage requests only once it is free.
        let host_free = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let flushed_on = Arc::new(ParkingMutex::new(Vec::new()));
        let (gate, threads) = (host_free.clone(), flushed_on.clone());
        let handle = connector_store(move || {
            threads.lock().push(std::thread::current().id());
            let (free, changed) = &*gate;
            let (free, _) = changed
                .wait_timeout_while(
                    free.lock().unwrap(),
                    std::time::Duration::from_secs(10),
                    |free| !*free,
                )
                .unwrap();
            if *free {
                Ok(())
            } else {
                Err("the host never answered".into())
            }
        });
        let pins = Pins::of(&serde_json::json!({"persistence_handle": handle}));
        assert_eq!(
            invoke("handle.release", serde_json::json!({"handle": handle}))["closed"],
            false
        );
        // The host thread's call ends and drops the last pin; then the host is free.
        drop(pins);
        *host_free.0.lock().unwrap() = true;
        host_free.1.notify_all();
        let deadline = Instant::now() + std::time::Duration::from_secs(20);
        // The store left its table with the release; its flush is what the close still owes.
        while flushed_on.lock().is_empty() {
            assert!(
                Instant::now() < deadline,
                "the released store was never flushed"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!global_registry().persistence.contains_key(&handle));
        let host_thread = std::thread::current().id();
        let flushed_on = flushed_on.lock();
        assert!(
            flushed_on.iter().all(|thread| *thread != host_thread),
            "the flush ran on the host thread"
        );
    }

    /// A store backed by a host connector that answers only while its host thread is free, the
    /// switch that says whether it is, and the threads its requests arrived on.
    #[allow(clippy::type_complexity)]
    fn busy_host_store() -> (
        String,
        Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
        Arc<ParkingMutex<Vec<std::thread::ThreadId>>>,
    ) {
        let host_free = Arc::new((std::sync::Mutex::new(true), std::sync::Condvar::new()));
        let asked_on = Arc::new(ParkingMutex::new(Vec::new()));
        let (gate, threads) = (host_free.clone(), asked_on.clone());
        let store = connector_store(move || {
            threads.lock().push(std::thread::current().id());
            let (free, changed) = &*gate;
            let (free, _) = changed
                .wait_timeout_while(
                    free.lock().unwrap(),
                    std::time::Duration::from_secs(10),
                    |free| !*free,
                )
                .unwrap();
            if *free {
                Ok(())
            } else {
                Err("the host never answered".into())
            }
        });
        (store, host_free, asked_on)
    }

    fn set_host_free(host_free: &(std::sync::Mutex<bool>, std::sync::Condvar), free: bool) {
        *host_free.0.lock().unwrap() = free;
        host_free.1.notify_all();
    }

    fn prepare_run(store: &str, run_id: &str) -> serde_json::Value {
        invoke(
            "eval.run.prepare",
            serde_json::json!({"cases": [{"input": "x"}], "handle": store, "run_id": run_id}),
        )
    }

    /// A run with a claim in a store a host connector backs ends on a host thread (the last pin of
    /// the released run dropped there, an explicit close, the reaper in another call) without a
    /// wait for the host: that thread is the one that has to answer. The claim is released on
    /// another thread once the host is free.
    #[test]
    fn ending_a_run_claimed_in_a_connector_store_does_not_wait_for_the_host() {
        for path in ["pin", "close", "reap"] {
            let (store, host_free, asked_on) = busy_host_store();
            let run_id = format!("run_{}", uuid::Uuid::new_v4().simple());
            let run = prepare_run(&store, &run_id)["run_handle"]
                .as_str()
                .unwrap()
                .to_owned();
            let pins = (path == "pin").then(|| {
                let pins = Pins::of(&serde_json::json!({"run_handle": run}));
                assert_eq!(
                    invoke("handle.release", serde_json::json!({"handle": run}))["closed"],
                    false
                );
                pins
            });
            // The host thread (this one) is in a call that ends the run; then it is free.
            set_host_free(&host_free, false);
            asked_on.lock().clear();
            match path {
                "pin" => drop(pins),
                "close" => assert_eq!(
                    invoke("handle.close", serde_json::json!({"handle": run}))["closed"],
                    true
                ),
                _ => super::super::eval::reap_for_test(global_registry(), &run),
            }
            assert!(
                !global_registry().eval_runs.contains_key(&run),
                "{path}: the run did not end while the host was busy"
            );
            set_host_free(&host_free, true);
            let deadline = Instant::now() + std::time::Duration::from_secs(20);
            while super::super::eval::release_is_pending(&store, &run_id) {
                assert!(
                    Instant::now() < deadline,
                    "{path}: the release never landed"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let host_thread = std::thread::current().id();
            {
                let asked_on = asked_on.lock();
                assert!(!asked_on.is_empty(), "{path}: the claim was never released");
                assert!(
                    asked_on.iter().all(|thread| *thread != host_thread),
                    "{path}: the claim was released on the host thread"
                );
            }
            assert_eq!(
                invoke("handle.close", serde_json::json!({"handle": store}))["closed"],
                true
            );
        }
    }

    /// A run closed and claimed again under the same id, before the release of the old claim has
    /// reached the host: the new claim does not wait for it (on a one-thread host it never could),
    /// and the release, landing later, leaves the new claim.
    #[test]
    fn a_claim_takes_over_from_a_release_still_in_flight() {
        for operation in ["eval.run.prepare", "eval.run.claim"] {
            // The release's own requests block until the test lets them through; every other
            // request is answered at once, as a pumped call's are.
            let gate = Arc::new((std::sync::Mutex::new(true), std::sync::Condvar::new()));
            let held = gate.clone();
            let store = connector_store(move || {
                let thread = std::thread::current();
                if thread.name() == Some("ish-handle-release") {
                    let (open, changed) = &*held;
                    let _open = changed
                        .wait_timeout_while(
                            open.lock().unwrap(),
                            std::time::Duration::from_secs(60),
                            |open| !*open,
                        )
                        .unwrap();
                }
                Ok(())
            });
            let run_id = format!("run_{}", uuid::Uuid::new_v4().simple());
            let run = prepare_run(&store, &run_id)["run_handle"]
                .as_str()
                .unwrap()
                .to_owned();
            set_host_free(&gate, false);
            invoke("handle.close", serde_json::json!({"handle": run}));
            let started = Instant::now();
            let claimed = if operation == "eval.run.prepare" {
                prepare_run(&store, &run_id)
            } else {
                invoke(
                    operation,
                    serde_json::json!({"handle": store, "run_id": run_id}),
                )
            };
            assert!(
                started.elapsed() < std::time::Duration::from_secs(30),
                "{operation} waited for the release in flight"
            );
            set_host_free(&gate, true);
            let deadline = Instant::now() + std::time::Duration::from_secs(20);
            while super::super::eval::release_is_pending(&store, &run_id) {
                assert!(Instant::now() < deadline, "the release never ended");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            // The late release left the new claim: the run is still taken.
            let again: serde_json::Value = serde_json::from_str(&super::super::ish_invoke_json(
                "eval.run.claim",
                &serde_json::json!({"handle": store, "run_id": run_id}).to_string(),
            ))
            .unwrap();
            assert!(
                again["error"]
                    .as_str()
                    .is_some_and(|error| error.contains("already in progress")),
                "{operation}: {again} after {claimed}"
            );
            if let Some(run) = claimed["run_handle"].as_str() {
                invoke("handle.close", serde_json::json!({"handle": run}));
            }
            global_registry().persistence.remove(&store);
        }
    }

    /// A release that fails after the run was closed (the close has answered already) does not
    /// strand the run id: the next claim of that run takes it over.
    #[test]
    fn a_failed_release_is_healed_by_the_next_claim() {
        for operation in ["eval.run.prepare", "eval.run.claim"] {
            let store = connector_store(|| {
                if std::thread::current().name() == Some("ish-handle-release") {
                    return Err("the network is down".into());
                }
                Ok(())
            });
            let run_id = format!("run_{}", uuid::Uuid::new_v4().simple());
            let run = prepare_run(&store, &run_id)["run_handle"]
                .as_str()
                .unwrap()
                .to_owned();
            invoke("handle.close", serde_json::json!({"handle": run}));
            match operation {
                "eval.run.prepare" => {
                    let again = prepare_run(&store, &run_id)["run_handle"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                    invoke("handle.close", serde_json::json!({"handle": again}));
                }
                _ => {
                    invoke(
                        operation,
                        serde_json::json!({"handle": store, "run_id": run_id}),
                    );
                }
            }
            global_registry().persistence.remove(&store);
        }
    }

    /// The reaper takes an abandoned run whose store was closed since: there is nothing left to
    /// release, and the run does not hold its slot for ever.
    #[test]
    fn the_reaper_takes_a_run_whose_store_was_closed() {
        let store = invoke("persistence.create", serde_json::json!({"mode": "memory"}))["handle"]
            .as_str()
            .unwrap()
            .to_owned();
        let run_id = format!("run_{}", uuid::Uuid::new_v4().simple());
        let run = prepare_run(&store, &run_id)["run_handle"]
            .as_str()
            .unwrap()
            .to_owned();
        invoke("handle.close", serde_json::json!({"handle": store}));
        super::super::eval::reap_for_test(global_registry(), &run);
        assert!(!global_registry().eval_runs.contains_key(&run));
    }

    /// A run that ends after its store was closed leaves its claim to the next one: the run id is
    /// free again once the store is opened again.
    #[test]
    fn a_run_ended_after_its_store_closed_does_not_keep_its_run_id() {
        for path in ["close", "release", "reap"] {
            let dir = tempfile::tempdir().unwrap();
            let request = serde_json::json!({"path": dir.path().join("claims.db")});
            let open = || {
                invoke("persistence.create", request.clone())["handle"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            };
            let store = open();
            let run_id = format!("run_{}", uuid::Uuid::new_v4().simple());
            let run = prepare_run(&store, &run_id)["run_handle"]
                .as_str()
                .unwrap()
                .to_owned();
            invoke("handle.close", serde_json::json!({"handle": store}));
            match path {
                "reap" => super::super::eval::reap_for_test(global_registry(), &run),
                "close" => {
                    invoke("handle.close", serde_json::json!({"handle": run}));
                }
                _ => {
                    invoke("handle.release", serde_json::json!({"handle": run}));
                    let deadline = Instant::now() + std::time::Duration::from_secs(20);
                    while global_registry().eval_runs.contains_key(&run) {
                        assert!(Instant::now() < deadline, "the run never closed");
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                }
            }
            let store = open();
            let again = prepare_run(&store, &run_id);
            assert!(again["run_handle"].is_string(), "{path}: {again}");
            invoke(
                "handle.close",
                serde_json::json!({"handle": again["run_handle"]}),
            );
            invoke("handle.close", serde_json::json!({"handle": store}));
        }
    }

    /// Releasing a handle again while its close still runs closes nothing: exactly one of two
    /// releases says it closed the handle.
    #[test]
    fn only_one_release_of_a_handle_still_closing_says_it_closed_it() {
        let (store, host_free, _) = busy_host_store();
        set_host_free(&host_free, false);
        let release =
            || invoke("handle.release", serde_json::json!({"handle": store}))["closed"].clone();
        let (first, second) = (release(), release());
        set_host_free(&host_free, true);
        assert_eq!((first, second), (true.into(), false.into()));
        let deadline = Instant::now() + std::time::Duration::from_secs(20);
        while global_registry().persistence.contains_key(&store) {
            assert!(Instant::now() < deadline, "the released store never closed");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// A run released by its SDK object closes on a thread of its own; a claim of the same run
    /// made as soon as the release returned does not find it in progress.
    #[test]
    fn a_claim_right_after_a_run_was_released_takes_over() {
        let (store, _, _) = busy_host_store();
        let run_id = format!("run_{}", uuid::Uuid::new_v4().simple());
        let run = prepare_run(&store, &run_id)["run_handle"]
            .as_str()
            .unwrap()
            .to_owned();
        // The closing thread stops before the close has released anything.
        let (go, gone) = std::sync::mpsc::channel::<()>();
        let gone = ParkingMutex::new(gone);
        crate::ffi::test_pause::set("release.begun", &run, move || {
            let _ = gone.lock().recv_timeout(std::time::Duration::from_secs(20));
        });
        assert_eq!(
            invoke("handle.release", serde_json::json!({"handle": run}))["closed"],
            true
        );
        let claimed: serde_json::Value = serde_json::from_str(&super::super::ish_invoke_json(
            "eval.run.claim",
            &serde_json::json!({"handle": store, "run_id": run_id}).to_string(),
        ))
        .unwrap();
        drop(go);
        crate::ffi::test_pause::clear(&run);
        assert_eq!(claimed["ok"], true, "{claimed}");
    }

    /// With no thread to release on, ending a run still does not call the host on the thread that
    /// ends it; the claim is left to the next claim of the run.
    #[test]
    fn with_no_release_thread_a_claim_is_left_to_the_next_one() {
        let (store, _, asked_on) = busy_host_store();
        let run_id = format!("run_{}", uuid::Uuid::new_v4().simple());
        let run = prepare_run(&store, &run_id)["run_handle"]
            .as_str()
            .unwrap()
            .to_owned();
        asked_on.lock().clear();
        REFUSE_THREADS.with(|refuse| refuse.set(true));
        let closed = invoke("handle.close", serde_json::json!({"handle": run}));
        REFUSE_THREADS.with(|refuse| refuse.set(false));
        assert_eq!(closed["closed"], true);
        assert!(asked_on.lock().is_empty(), "the close called the host");
        let again = prepare_run(&store, &run_id)["run_handle"]
            .as_str()
            .unwrap()
            .to_owned();
        invoke("handle.close", serde_json::json!({"handle": again}));
    }

    /// A panic while a run's claim is released opens the run again: it can still be closed.
    #[test]
    fn a_panic_while_releasing_leaves_the_run_open() {
        let run = invoke(
            "eval.run.prepare",
            serde_json::json!({"cases": [{"input": "x"}]}),
        )["run_handle"]
            .as_str()
            .unwrap()
            .to_owned();
        crate::ffi::test_pause::set("release.begun", &run, || panic!("injected"));
        let unwound = std::panic::catch_unwind(|| {
            super::super::eval::close_eval_run(global_registry(), &run)
        });
        crate::ffi::test_pause::clear(&run);
        assert!(unwound.is_err());
        assert_eq!(
            invoke("handle.close", serde_json::json!({"handle": run}))["closed"],
            true
        );
    }

    /// A failed finish whose release the store refuses reports it and leaves the run open: the
    /// finish can be repeated.
    #[test]
    fn a_release_that_fails_opens_the_run_again() {
        let failing = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fail = failing.clone();
        let store = connector_store(move || {
            if fail.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("the store is away".into());
            }
            Ok(())
        });
        let run_id = format!("run_{}", uuid::Uuid::new_v4().simple());
        let run = prepare_run(&store, &run_id)["run_handle"]
            .as_str()
            .unwrap()
            .to_owned();
        let finish = serde_json::json!({"run_handle": run, "status": "failed"});
        failing.store(true, std::sync::atomic::Ordering::SeqCst);
        let refused: serde_json::Value = serde_json::from_str(&super::super::ish_invoke_json(
            "eval.run.finish",
            &finish.to_string(),
        ))
        .unwrap();
        assert_eq!(refused["ok"], false, "{refused}");
        failing.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(invoke("eval.run.finish", finish)["released"], true);
        global_registry().persistence.remove(&store);
    }

    /// A failed or cancelled finish releases the claim of its own run only: a claim another runner
    /// made since (the lease of this one ran out) stays, and its evaluation is saved.
    #[test]
    fn a_failed_finish_leaves_the_claim_another_runner_holds() {
        for kind in ["sqlite", "connector"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("claims.db");
            let connector = probe_connector(|| Ok(()));
            let store = match kind {
                "sqlite" => invoke("persistence.create", serde_json::json!({"path": path}))
                    ["handle"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
                _ => store_on(connector.clone()),
            };
            let run_id = format!("run_{}", uuid::Uuid::new_v4().simple());
            let prepare = || {
                prepare_run(&store, &run_id)["run_handle"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            };
            let first = prepare();
            if kind == "connector" {
                use crate::persistence::StorageConnector;
                let records = &connector.inner;
                let mut claim = records
                    .get("evaluation_run_claims", &run_id)
                    .unwrap()
                    .unwrap();
                claim["lease_until"] = serde_json::json!(1.0);
                records
                    .put("evaluation_run_claims", &run_id, claim)
                    .unwrap();
            } else {
                rusqlite::Connection::open(&path)
                    .unwrap()
                    .execute(
                        "UPDATE evaluation_run_claim_owners SET lease_until = 1.0",
                        [],
                    )
                    .unwrap();
            }
            let second = prepare();
            let failed = invoke(
                "eval.run.finish",
                serde_json::json!({"run_handle": first, "status": "failed"}),
            );
            assert_eq!(failed["released"], false, "{kind}: {failed}");
            invoke(
                "eval.run.record_case",
                serde_json::json!({"run_handle": second, "agent_result": {"output": "x"}}),
            );
            let done = invoke("eval.run.finish", serde_json::json!({"run_handle": second}));
            assert_eq!(done["finished"], true, "{kind}: {done}");
            global_registry().persistence.remove(&store);
        }
    }

    /// A close that panics on its thread leaves nothing behind: the handle was gone when the release
    /// answered, and the next claim of the run takes it over.
    #[test]
    fn a_close_that_panics_leaves_the_handle_released() {
        let store = connector_store(|| Ok(()));
        let run_id = format!("run_{}", uuid::Uuid::new_v4().simple());
        let run = prepare_run(&store, &run_id)["run_handle"]
            .as_str()
            .unwrap()
            .to_owned();
        let (reached, panicking) = std::sync::mpsc::channel();
        let reached = ParkingMutex::new(reached);
        super::super::test_pause::set("release.begun", &run, move || {
            let _ = reached.lock().send(());
            panic!("the close fails");
        });
        let release = serde_json::json!({"handle": run});
        assert_eq!(invoke("handle.release", release.clone())["closed"], true);
        panicking
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("the close never ran");
        super::super::test_pause::clear(&run);
        assert_eq!(invoke("handle.release", release)["closed"], false);
        invoke(
            "eval.run.claim",
            serde_json::json!({"handle": store, "run_id": run_id}),
        );
        global_registry().persistence.remove(&store);
    }

    /// The evaluation operations that write a run call its store with no guard of the store map
    /// held (the catalog test below cannot make their requests from the schema).
    #[test]
    fn saving_a_run_holds_no_guard_of_the_store_map() {
        let cases = serde_json::json!(
            [{"id": "c", "input": "x", "observed": {"output": "x"}, "expected": {"expected_output_contains": "x"}}]
        );
        let artifact = invoke("eval.suite", serde_json::json!({"cases": cases}));
        for operation in ["save", "save_claimed", "suite", "finish"] {
            let held = Arc::new(ParkingMutex::new(Vec::new()));
            let named = Arc::new(OnceLock::<String>::new());
            let (record, name) = (held.clone(), named.clone());
            let store = connector_store(move || {
                if let Some(store) = name.get() {
                    record.lock().push(store_map_is_held(store));
                }
                Ok(())
            });
            let run_id = format!("run_{}", uuid::Uuid::new_v4().simple());
            let mut request = serde_json::json!({"handle": store, "run_id": run_id});
            let run = (operation == "finish").then(|| {
                let run = prepare_run(&store, &run_id)["run_handle"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                invoke(
                    "eval.run.record_case",
                    serde_json::json!({"run_handle": run, "agent_result": {"output": "x"}}),
                );
                run
            });
            if operation == "save_claimed" {
                invoke("eval.run.claim", request.clone());
            }
            named.set(store.clone()).unwrap();
            match operation {
                "finish" => {
                    invoke("eval.run.finish", serde_json::json!({"run_handle": run}));
                }
                "suite" => {
                    request["cases"] = cases.clone();
                    invoke("eval.suite", request);
                }
                _ => {
                    request["artifact"] = artifact.clone();
                    invoke(&format!("eval.run.{operation}"), request);
                }
            }
            let held = held.lock().clone();
            assert!(!held.is_empty(), "{operation} never called its store");
            assert!(!held.contains(&true), "{operation}: {held:?}");
            global_registry().persistence.remove(&store);
        }
    }

    /// (After a close or a reap the run has left the registry before the release, so the run's
    /// state is only in question for a finish.)
    ///
    /// A run's claim is released (by close, a failed finish or the reaper) with neither the run's
    /// state nor a guard of the store map held: the store may call the host, whose handler may
    /// open or close another store or use the run.
    #[test]
    fn a_run_releases_its_claim_with_no_lock_held() {
        for path in ["close", "finish", "reap"] {
            // What the store's connector saw at each request once armed: (store map locked, run locked).
            let seen = Arc::new(ParkingMutex::new(Vec::new()));
            let named = Arc::new(OnceLock::<(String, String)>::new());
            let (record, names) = (seen.clone(), named.clone());
            let store = connector_store(move || {
                if let Some((store, run)) = names.get() {
                    let store_locked = store_map_is_held(store);
                    let run_locked = super::super::eval::run_is_locked(global_registry(), run);
                    record.lock().push((store_locked, run_locked));
                }
                Ok(())
            });
            let run_id = format!("run_{}", uuid::Uuid::new_v4().simple());
            let run = invoke(
                "eval.run.prepare",
                serde_json::json!({"cases": [{"input": "x"}], "handle": store, "run_id": run_id}),
            )["run_handle"]
                .as_str()
                .unwrap()
                .to_owned();
            named.set((store.clone(), run.clone())).unwrap();
            match path {
                "close" => assert_eq!(
                    invoke("handle.close", serde_json::json!({"handle": run}))["closed"],
                    true
                ),
                "finish" => assert_eq!(
                    invoke(
                        "eval.run.finish",
                        serde_json::json!({"run_handle": run, "status": "failed"})
                    )["released"],
                    true
                ),
                _ => super::super::eval::reap_for_test(global_registry(), &run),
            }
            assert!(!global_registry().eval_runs.contains_key(&run), "{path}");
            let deadline = Instant::now() + std::time::Duration::from_secs(20);
            while super::super::eval::release_is_pending(&store, &run_id) {
                assert!(
                    Instant::now() < deadline,
                    "{path}: the release never landed"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let seen = seen.lock().clone();
            assert!(!seen.is_empty(), "{path}: the claim was never released");
            assert!(
                seen.iter().all(|locks| *locks == (false, false)),
                "{path}: (store map locked, run locked) = {seen:?}"
            );
            assert_eq!(
                invoke("handle.close", serde_json::json!({"handle": store}))["closed"],
                true
            );
        }
    }
    /// A request for an operation made from its schema: every member it requires, with a value of
    /// the member's type, and `store` for every member that takes a store.
    fn request_naming_the_store(schema: &serde_json::Value, store: &str) -> serde_json::Value {
        fn value_of(schema: &serde_json::Value) -> serde_json::Value {
            if let Some(first) = schema["enum"].as_array().and_then(|values| values.first()) {
                return first.clone();
            }
            match schema["type"].as_str() {
                Some("string") => "x".into(),
                Some("integer") => 1.into(),
                Some("number") => 1.0.into(),
                Some("boolean") => false.into(),
                Some("array") => serde_json::json!([]),
                _ => serde_json::json!({}),
            }
        }
        let mut request = serde_json::Map::new();
        let required: Vec<&str> = schema["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .collect();
        for (name, member) in schema["properties"].as_object().into_iter().flatten() {
            if takes_a_store(name, member) {
                request.insert(name.clone(), store.into());
            } else if required.contains(&name.as_str()) {
                request.insert(name.clone(), value_of(member));
            }
        }
        request.into()
    }

    /// Whether the request member `name` can name a persistence store: the member of that kind, or
    /// the `handle` of an operation on a handle.
    fn takes_a_store(name: &str, member: &serde_json::Value) -> bool {
        member["x-ish-handle"] == "persistence" || matches!(name, "handle" | "persistence_handle")
    }

    /// No operation of the catalog calls a store with a guard of the store map held (the store may
    /// call the host, whose handler may open or close another store). Every operation whose
    /// request can name a store is called with a store a connector backs, on a request made from
    /// its schema, so an operation added to the catalog is checked too; the connector looks at the
    /// map at each of its requests.
    #[test]
    fn no_operation_calls_a_store_with_the_store_map_held() {
        let catalog = super::super::abi_operation_schemas();
        let mut reached = std::collections::BTreeSet::new();
        let mut called = 0;
        for (operation, entry) in catalog["operations"].as_object().unwrap() {
            let schema = &entry["request_schema"];
            let names_a_store = schema["properties"].as_object().is_some_and(|members| {
                members
                    .iter()
                    .any(|(name, member)| takes_a_store(name, member))
            });
            // A cancellable operation runs an agent, a workflow or a server: it needs a model or a
            // host, not a request made from a schema.
            if !names_a_store || entry["cancellable"] == true {
                continue;
            }
            let held = Arc::new(ParkingMutex::new(Vec::new()));
            let named = Arc::new(OnceLock::<String>::new());
            let (record, name) = (held.clone(), named.clone());
            let store = connector_store(move || {
                if let Some(store) = name.get() {
                    let mut held = record.lock();
                    // One held guard is enough to fail; the wait for it is not repeated.
                    if !held.contains(&true) {
                        held.push(store_map_is_held(store));
                    }
                }
                Ok(())
            });
            named.set(store.clone()).unwrap();
            // Most of these operations refuse the request (a store where they take another
            // handle, a value that is only of the right type): what counts is what the store saw.
            let request = request_naming_the_store(schema, &store).to_string();
            let answer: serde_json::Value =
                serde_json::from_str(&crate::ffi::ish_invoke_json(operation, &request)).unwrap();
            called += 1;
            let held = held.lock().clone();
            assert!(
                !held.contains(&true),
                "{operation} called its store with the store map held"
            );
            if !held.is_empty() {
                reached.insert(operation.clone());
            }
            // What the operation opened goes, and the store with it (a close could fail on what
            // the operation left in it).
            if let Some(opened) = answer["data"]["handle"].as_str() {
                let close = serde_json::json!({"handle": opened}).to_string();
                crate::ffi::ish_invoke_json("handle.close", &close);
            }
            global_registry().persistence.remove(&store);
        }
        // The check is of something: operations of every family that works on a store reached it.
        let families: std::collections::BTreeSet<&str> = reached
            .iter()
            .filter_map(|operation| operation.split('.').next())
            .collect();
        for family in [
            "approval",
            "eval",
            "handle",
            "persistence",
            "runner",
            "workflow",
        ] {
            assert!(
                families.contains(family),
                "no {family} operation reached the store (of {called} called): {reached:?}"
            );
        }
    }
    /// A context and a memory bound to a store are written to it with no guard of their own
    /// maps held (the store may call the host, whose handler may open or close another context
    /// or memory).
    #[test]
    fn a_bound_context_and_memory_are_persisted_with_no_map_guard_held() {
        for kind in ["context", "memory"] {
            let held = Arc::new(ParkingMutex::new(Vec::new()));
            let named = Arc::new(OnceLock::<String>::new());
            let (record, name) = (held.clone(), named.clone());
            let store = connector_store(move || {
                let Some(handle) = name.get().cloned() else {
                    return Ok(());
                };
                let mut held = record.lock();
                if !held.contains(&true) {
                    let reg = global_registry();
                    held.push(map_is_held(move || {
                        if kind == "context" {
                            drop(reg.contexts.get_mut(&handle));
                            drop(reg.context_persistence.get_mut(&handle));
                        } else {
                            drop(reg.memories.get_mut(&handle));
                            drop(reg.memory_persistence.get_mut(&handle));
                        }
                    }));
                }
                Ok(())
            });
            let bound = invoke(
                &format!("{kind}.create"),
                serde_json::json!({"persistence_handle": store, "namespace": "n"}),
            )["handle"]
                .as_str()
                .unwrap()
                .to_owned();
            named.set(bound.clone()).unwrap();
            let (operation, text) = if kind == "context" {
                ("context.set", "value")
            } else {
                ("memory.store", "content")
            };
            invoke(
                operation,
                serde_json::json!({"handle": bound, "key": "k", text: "v"}),
            );
            let held = held.lock().clone();
            assert!(!held.is_empty(), "{operation} never wrote to its store");
            assert!(
                !held.contains(&true),
                "{operation} wrote to its store with a guard of its map held"
            );
            invoke("handle.close", serde_json::json!({"handle": bound}));
            global_registry().persistence.remove(&store);
        }
    }
}
