import pytest
import ish
from ish.primitives import (
    Agent,
    Runner,
    Tool,
    Subagent,
    tool,
    subagent,
    workflow,
    step,
    DurableWorkflow,
    StepPrimitive,
    BasePrimitive,
    InterceptorRegistry,
    BaseInterceptor,
    MetricsInterceptor,
    GuardrailInterceptor,
    PermissionRule,
    PermissionsManager,
    PermissionsInterceptor,
    PlanStep,
    Plan,
    PlanningInterceptor,
    AsyncJob,
    AsyncDelegationFleet,
    EntityType,
    LifecycleContext,
    AgentResult,
    ChatMessage,
    ToolCall,
    ModelResponse,
    ApprovalRequired,
    StreamEvent,
)
from ish.context import (
    Context,
    ContextEntry,
    ContextOffloadInterceptor,
    ContextCompactor,
    mark_prompt_cacheable,
)
from ish.memory import (
    AgentsMdMemory,
    MemoryStore,
    ScopedMemoryEntry,
)
from ish.events import (
    EventBus,
    ChannelEvent,
)
from ish.skills import (
    Skill,
    SkillRegistry,
    create_skill_tool,
)
from ish.integrations import (
    ModelProvider,
    OpenAICompatibleModel,
    AnthropicModel,
    GeminiModel,
    OpenAIResponsesModel,
    resolve_model,
    MockModel,
    Sandbox,
    LocalSandbox,
    filesystem_tools,
    eval_code,
    SQLiteLogger,
    InMemoryPersistence,
    PersistenceProvider,
    SQLPersistence,
    resolve_persistence,
    HTTPServer,
    serve,
    MCPClient,
    RemoteMCPClient,
    load_mcp_tools,
    ACPServer,
    ACPMessage,
    A2AMessage,
    A2ARouter,
    AGUIEvent,
    AGUIStream,
)


def test_top_level_concept_submodules():
    """Verify that ish exposes its core concepts as top-level submodules."""
    assert hasattr(ish, "primitives")
    assert hasattr(ish, "context")
    assert hasattr(ish, "memory")
    assert hasattr(ish, "integrations")
    assert hasattr(ish, "events")
    assert hasattr(ish, "skills")


def test_primitives_exports():
    """Verify foundational primitives building blocks."""
    assert callable(tool)
    assert callable(subagent)
    assert callable(workflow)
    assert callable(step)
    assert issubclass(Tool, BasePrimitive)
    assert issubclass(Subagent, BasePrimitive)
    assert issubclass(DurableWorkflow, BasePrimitive)
    assert Agent is not None
    assert Runner is not None


@pytest.mark.asyncio
async def test_concept_integration_flow():
    """Build a complete mini-system using the new concept imports."""
    # 1. Context: Working scratchpad
    ctx = Context(initial_data={"project": "ish-engine"})
    ctx.set("architecture", "concept-based")

    # 2. Memory: Persistent agent memory
    mem = MemoryStore(
        initial_entries=[
            ScopedMemoryEntry(
                key="guideline", value="Keep dependencies zero", scope="agent"
            )
        ]
    )

    # 3. Integrations: Model mock
    model = MockModel(responses=[ModelResponse(content="Task complete successfully.")])

    # 4. Events: Signaling
    bus = EventBus()
    received_events = []
    bus.subscribe("system.*", lambda e: received_events.append(e))
    await bus.publish("system.ready", {"status": "ok"}, source="tester")

    assert len(received_events) == 1
    assert received_events[0].topic == "system.ready"

    # 5. Primitives: Create and execute agent
    agent = Agent(
        name="concept_test_agent",
        model=model,
        context=ctx,
        memory=mem,
    )

    res = await agent.run("Verify concept architecture")
    assert res.content == "Task complete successfully."
    assert ctx.get("architecture") == "concept-based"
    assert mem.get("guideline", scope="agent") == "Keep dependencies zero"
