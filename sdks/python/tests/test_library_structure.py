from mock_model import MockModel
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
    MetricsInterceptor,
    PermissionRule,
    PermissionsManager,
    PlanStep,
    Plan,
    AsyncJob,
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
    ContextCompactor,
    mark_prompt_cacheable,
)
from ish.memory import (
    AgentsMdMemory,
    MemoryStore,
)
from ish.events import (
    EventBus,
    ChannelEvent,
)
from ish.skills import (
    Skill,
    SkillRegistry,
)
from ish.integrations import (
    ModelProvider,
    OpenAICompatibleModel,
    AnthropicModel,
    GeminiModel,
    OpenAIResponsesModel,
    resolve_model,
    Sandbox,
    LocalSandbox,
    filesystem_tools,
    eval_code,
    SQLiteLogger,
    PersistenceProvider,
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


def test_agent_does_not_expose_python_only_memory_aggregation():
    with pytest.raises(TypeError, match="memory"):
        Agent(name="memory-api-check", memory=None)


@pytest.mark.asyncio
async def test_concept_integration_flow():
    """Build a complete mini-system using the new concept imports."""
    # 1. Context: Working scratchpad
    ctx = Context()
    ctx.set("project", "ish-engine")
    ctx.set("architecture", "concept-based")

    # 2. Memory: Rust-backed memory operations, attached explicitly to the run
    mem = MemoryStore()
    mem.store("guideline", "Keep dependencies zero", scope="agent")

    # 3. Integrations: Model mock
    model = MockModel(responses=[ModelResponse(content="Task complete successfully.")])

    # 4. Events: Signaling
    bus = EventBus()
    subscription = bus.subscribe("system.*")
    await bus.publish("system.ready", {"status": "ok"}, source="tester")

    assert bus.poll(subscription)["messages"] == ['{"status":"ok"}']

    # 5. Primitives: Create and execute agent
    agent = Agent(
        name="concept_test_agent",
        model=model,
        context=ctx,
        instructions=mem.get_system_prompt_block(),
        tools=mem.get_tools(),
    )

    res = await agent.run("Verify concept architecture")
    assert res.content == "Task complete successfully."
    assert ctx.get("architecture") == "concept-based"
    assert mem.get("guideline", scope="agent") == "Keep dependencies zero"
