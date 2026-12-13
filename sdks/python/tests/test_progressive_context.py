"""An Agent given a ProgressiveContext offers the model only the blackboard tool (as in 0.1.0 and 0.1.2)."""
from ish import AgentRequest
from ish import Agent, ContextStore, HostModelProvider, ProgressiveContext


async def _model_tool_names(context):
    seen = []
    await Agent(request=AgentRequest(agent_name="a", model_provider=HostModelProvider(lambda request: seen.append(request) or {"content": "done"}), context=context)).run_async("go")
    return [tool["function"]["name"] for tool in seen[0].tools]


async def test_progressive_context_mounts_only_the_blackboard_tool():
    assert await _model_tool_names(ProgressiveContext(ContextStore(blackboard_only=True))) == ["blackboard"]


async def test_plain_context_still_mounts_its_context_tools():
    names = await _model_tool_names(ContextStore())
    assert names[0] == "blackboard" and "write_context" in names and "list_context" in names
