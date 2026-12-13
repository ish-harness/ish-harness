from ish.functions import mark_prompt_cacheable
from ish.dto import AsyncJob, ContextEntry, PermissionRule
from ish import AgentRequest
from mock_model import host_model, host_of, MockModel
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
    DurableWorkflow,
    BasePrimitive,
    PermissionsManager,
    Plan,
    EntityType,
    LifecycleContext,
    AgentResult,
    ChatMessage,
    ToolCall,
    ModelResponse,
    ApprovalRequiredError,
    StreamEvent,
)
from ish.context import (
    ContextStore,
    ContextCompactor,
)
from ish.memory import (
    AgentsMdMemory,
    MemoryStore,
)
from ish.events import (
    EventBus,
    DurableMailbox,
)
from ish import McpClient, McpToolSet, MetricsInterceptor
from ish.skills import (
    Skill,
    SkillCatalog,
)
from ish.integrations import (
    ModelProvider,
    Sandbox,
    LocalSandbox,
    filesystem_tools,
    CodeEvaluator,
    WebTools,
    TransactionalSideEffect,
    PersistenceStore,
    AgentHttpServer,
    HttpAgentAdapter,
    ACPServer,
    A2ARouter,
    AGUIEvent,
)



def test_generated_public_api_exports_the_new_top_level_names():
    for name in ("WorkflowGraphBuilder", "with_delegation", "delegation_from_context", "CodeEvaluator", "WebTools"):
        assert hasattr(ish, name), name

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
    assert issubclass(Tool, BasePrimitive)
    assert issubclass(Subagent, BasePrimitive)
    assert not issubclass(DurableWorkflow, BasePrimitive)  # a generated facade over Rust's workflow handle
    assert Agent is not None
    assert Runner is not None


def test_agent_does_not_expose_python_only_memory_aggregation():
    with pytest.raises(TypeError, match="'memory'"):
        host_of(Agent(request=AgentRequest(agent_name="memory-api-check", memory=None)))


@pytest.mark.asyncio
async def test_concept_integration_flow():
    """Build a complete mini-system using the new concept imports."""
    # 1. Context: Working scratchpad
    ctx = ContextStore()
    ctx.set("project", "ish-engine")
    ctx.set("architecture", "concept-based")

    # 2. Memory: Rust-backed memory operations, attached explicitly to the run
    mem = MemoryStore()
    mem.store("guideline", "Keep dependencies zero", scope="agent")

    # 3. Integrations: Model mock
    model = MockModel(responses=[ModelResponse(content="Task complete successfully.")])

    # 4. Events: Signaling
    bus = EventBus()
    subscription = bus.subscribe(pattern="system.*")
    bus.publish("system.ready", payload={"status": "ok"}, source="tester")

    assert bus.poll(subscription)["messages"] == ['{"status":"ok"}']

    # 5. Primitives: Create and execute agent
    agent = Agent(request=AgentRequest(
        agent_name="concept_test_agent",
        model_provider=host_model(model),
        context=ctx,
        instructions=mem.get_system_prompt_block(),
        tools=mem.agent_tools(),
    ))

    res = await agent.run_async("Verify concept architecture")
    assert res.content == "Task complete successfully."
    assert ctx.get("architecture")["value"] == "concept-based"
    assert mem.get("guideline", scope="agent") == "Keep dependencies zero"
