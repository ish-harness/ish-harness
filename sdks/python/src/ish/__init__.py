"""Ish Agent Harness - Lightweight, High-Performance Rust-Backed Multi-Agent Engine."""

from typing import Any
from . import _ish_core, primitives, context, memory, events, skills, integrations
from .decisions import DecisionsClient
from .primitives import (
    Agent,
    AgentResult,
    ApprovalRequired,
    AsyncJob,
    AsyncJobStore,
    AsyncDelegationFleet,
    BasePrimitive,
    BudgetExceededError,
    ChatMessage,
    CircularDelegationError,
    DataPlanePolicy,
    DataPlanePolicyError,
    DataPlanePolicyViolationError,
    DurableWorkflow,
    EntityType,
    GuardrailViolationError,
    LifecycleContext,
    LifecycleObserver,
    Metrics,
    MetricsInterceptor,
    ModelResponse,
    OTelGenAIInterceptor,
    OTelInterceptor,
    PermissionRule,
    PermissionsManager,
    Plan,
    PlanStep,
    PolicyDecision,
    RecursionDepthExceededError,
    RegisterAccessRule,
    RemoteAgent,
    Runner,
    SecretMasker,
    StepPrimitive,
    StreamEvent,
    Subagent,
    SubagentDefinition,
    Tool,
    ToolCall,
    Workflow,
    Condition,
    condition,
    step,
    subagent,
    tool,
    workflow,
)
from .context import (
    BM25Index,
    BlobTable,
    Context,
    ContextStore,
    ContextCompactor,
    ContextEntry,
    ContextOffloader,
    SharedScratchpad,
    mark_prompt_cacheable,
)
from .memory import AgentsMdMemory, MemoryStore, ScopedMemoryEntry
from .events import (
    BoundedMailbox,
    ChannelEvent,
    DurableMailbox,
    EventBus,
    MessageClass,
)
from .skills import (
    Skill,
    SkillActivation,
    SkillCatalog,
    SkillLoadResult,
    SkillRegistry,
)
from .integrations import (
    A2AMessage,
    A2ARouter,
    ACPMessage,
    ACPServer,
    AGUIEvent,
    AGUIStream,
    AnthropicModel,
    EnvironmentDriftError,
    GeminiModel,
    HostModelProvider,
    HostModelRequest,
    HTTPServer,
    HTTPServerPolicy,
    ConnectorPersistence,
    WorkflowAdapterPersistence,
    KernelSandbox,
    LocalSandbox,
    MCPClient,
    MCPPromptDefinition,
    MCPResourceDefinition,
    MCPResourceTemplateDefinition,
    MCPServer,
    MCPToolDefinition,
    MCPToolSet,
    ModelCascade,
    ModelProvider,
    OpenAICompatibleModel,
    OpenAIResponsesModel,
    PersistenceProvider,
    ProcessSandbox,
    RemoteMCPClient,
    SQLiteLogger,
    StorageConnector,
    assess_sandbox_profile,
    capture_environment_fingerprint,
    eval_code,
    fetch_page,
    filesystem_tools,
    load_mcp_tools,
    resolve_model,
    resolve_persistence,
    run_wasi_module,
    serve,
    verify_environment_integrity,
)
from .evaluation import (
    CaseResult,
    EvalCase,
    EvalSuiteResult,
    aggregate_eval_artifact_by_tag,
    build_eval_artifact,
    diff_eval_artifacts,
    evaluate_eval_quality_gate,
    replay_eval_artifact,
)

__version__, HAS_RUST_CORE = ("0.1.1", True)
model_supports_temperature = lambda model: _ish_core.model_supports_temperature_py(
    model
)
requires_reasoning_effort_none_for_tools = lambda model: (
    _ish_core.requires_reasoning_effort_none_for_tools_py(model)
)
(
    NativeEventBus,
    NativeObjectTable,
    NativeBlobTable,
    NativeSqliteWalLogger,
    NativeRunner,
) = (
    _ish_core.NativeEventBus,
    _ish_core.NativeObjectTable,
    _ish_core.NativeBlobTable,
    _ish_core.NativeSqliteWalLogger,
    _ish_core.NativeRunner,
)
(
    NativeMemoryStore,
    NativeAgentsMdMemory,
    NativeSkillCatalog,
    NativeSandbox,
    NativeBm25Index,
) = (
    _ish_core.NativeMemoryStore,
    _ish_core.NativeAgentsMdMemory,
    _ish_core.NativeSkillCatalog,
    _ish_core.NativeSandbox,
    _ish_core.NativeBm25Index,
)
(
    NativeLwwScratchpad,
    NativePermissionsManager,
    NativeSecretMasker,
    NativeCycleDetector,
    NativeGuardrailChecker,
) = (
    _ish_core.NativeLwwScratchpad,
    _ish_core.NativePermissionsManager,
    _ish_core.NativeSecretMasker,
    _ish_core.NativeCycleDetector,
    _ish_core.NativeGuardrailChecker,
)
NativeAcpSessionManager, NativePlan = (
    _ish_core.NativeAcpSessionManager,
    _ish_core.NativePlan,
)



from .context.document import DocumentIndex, ProgressiveContext
from .crypto import crypto_info, sha256
from .abi import abi_invoke, abi_schema, abi_validate
from .integrations import RunnerCheckpointStore
from .prompts import assemble_system_prompt


def __getattr__(name: str) -> Any:
    raise AttributeError(f"module 'ish' has no attribute '{name}'")
