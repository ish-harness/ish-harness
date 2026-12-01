pub use ish_caps as caps;
pub use ish_context as context;
pub use ish_data_plane as data_plane;
pub use ish_engine as engine;
pub use ish_eval as eval;
pub use ish_models as models;
pub use ish_storage as storage;
pub use ish_testkit as testkit;
pub(crate) use ish_workflows as workflows;

// Core Infrastructure & Supporting Modules
pub use ish_data_plane::{
    abi, approvals, barrier, crypto, fingerprint, interceptors, permissions, protocols, schema,
    types,
};
pub use ish_engine::subagents;
pub mod ffi;
pub mod http_server;

// Backward-compatible legacy module aliases
pub mod runner {
    pub use crate::engine::*;
}
pub mod sandbox {
    pub use crate::caps::os_sandbox::*;
}
#[cfg(feature = "wasm")]
pub mod sandbox_wasm {
    pub use crate::caps::wasm::*;
}
pub mod mcp {
    pub use crate::caps::mcp::*;
}
pub mod events {
    pub use crate::storage::mailbox::*;
}
pub mod persistence {
    pub use crate::storage::wal::*;
    pub use crate::storage::{InMemoryStorageConnector, SharedStorageConnector, StorageConnector};
}
pub mod eval_aggregate {
    pub use crate::eval::aggregate::*;
}
pub mod eval_diff {
    pub use crate::eval::diff::*;
}
pub mod eval_quality {
    pub use crate::eval::quality::*;
}
pub mod memory {
    pub use crate::context::memory::*;
}
pub mod search {
    pub use crate::context::search::*;
}
pub mod skills {
    pub use crate::context::skills::*;
}

pub use barrier::ArtifactBarrierConfig;
pub use context::{ContextEntry, ContextStore};
pub use crypto::{
    active_backend_name, detect_cpu_features, hash_sha256, hash_sha256_with_backend,
    CryptoBackendInfo,
};
pub use data_plane::{BlobTable, ObjectTable};
pub use eval_aggregate::aggregate_eval_artifact_by_tag;
pub use eval_quality::evaluate_eval_quality_gate;
pub use events::{
    BackpressureError, BoundedMailbox, ChannelEvent, ClaimedMailboxMessage, DeliveryGapEvent,
    EventBus, EventOverflowPolicy, FlowControlQuota, MessageClass, QueuedMessage, SqliteMailbox,
    TopicGrammar,
};
pub use ffi::{
    ish_ffi_abi_version, ish_ffi_agent_run_with_policy, ish_ffi_agent_stream,
    ish_ffi_agent_stream_with_policy, ish_ffi_call, ish_ffi_free,
    ish_ffi_persistence_open_connector, ish_invoke_json, json_operation_tool, IshLifecycleCallback,
    IshLifecycleResultFreeCallback, IshPolicyCheckCallback, IshStorageCallback,
    IshStorageCloseCallback, IshStorageResultFreeCallback, IshStreamEventCallback,
    UniversalHandleRegistry,
};
pub use interceptors::{
    build_otlp_span_json, project_otel_value, to_otel_hex, CycleDetector, GuardrailChecker,
    MetricsAccumulator, MetricsSnapshot, TraceContext, TraceParent,
};
pub use ish_workflows::graph::{
    Condition, ConditionOp, ConditionalBranch, GraphRunOutcome as WorkflowRunOutcome,
    GraphStepHandler as StepHandler, StateReducer,
};
pub use ish_workflows::step_store::{CallbackStepStore, WorkflowAdapterValue};
pub use ish_workflows::{
    RetryPolicy, Step, StepFn, Workflow, WorkflowStepDecision, WorkflowStepOptions,
};
pub use mcp::{
    client_catalog as mcp_client_catalog, client_notification as mcp_client_notification,
    client_request as mcp_client_request, client_result as mcp_client_result,
    client_result_for_id as mcp_client_result_for_id,
    client_route_response as mcp_client_route_response, client_tool_text as mcp_client_tool_text,
    client_tools as mcp_client_tools, complete_server_result as mcp_complete_server_result,
    complete_tool_call as mcp_complete_tool_call, server_dispatch as mcp_server_dispatch,
    MCP_LEGACY_VERSION, MCP_MODERN_VERSION, MCP_OLDEST_VERSION,
};
pub use memory::{AgentsMdMemory, MemoryStore};
pub use models::{MockModel, OpenAIModel};
pub use permissions::{
    check_network_domain, sanitize_data_plane, DataPlaneAccessControl, NativeDataPlanePolicy,
    PermissionDecision, PermissionRule, PermissionsManager, RegisterAccessRule, SecretMasker,
};
pub use persistence::{
    CapabilityTier, DurabilityError, InMemoryStorageConnector, OverflowPolicy,
    SharedStorageConnector, SideEffectIntent, SideEffectPreparation, SideEffectStatus,
    SqliteWalLogger, StepSnapshotRecord, StorageConnector, WalMode,
};
pub use protocols::{
    context_check_storage_path, context_check_storage_path_optional, context_create_storage_dir,
    evaluate_case_assertions, offload_large_output, AcpSessionManager,
};
pub use runner::{
    assemble_system_prompt, compact_and_tombstone_messages, dereference_json_value,
    dereference_json_value_with_policy, update_plan_tool_descriptor,
    update_plan_tool_parameters_schema, virtualize_tool_output, Agent, AgentBuilder,
    AsyncDelegationFleet, CoreRunner, PlanState, PlanStep, RunnerConfig,
};
pub use sandbox::LocalSandbox;
pub use search::{
    capture_environment_fingerprint, parse_skill_markdown, verify_environment_integrity, Bm25Index,
    LwwScratchpad,
};
pub use skills::{list_skill_subdir_files, read_skill_reference, SkillCatalog};
pub use types::*;
