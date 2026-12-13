"""A tool's own exception is shown to the model as a tool result and the run continues (0.1.0 wording); policy
exceptions still end the run and are re-raised as themselves."""
from ish import AgentRequest
import pytest
from mock_model import host_model, MockModel
from ish import Agent, ModelResponse, SkillCatalog, ToolCall, tool
from ish.primitives.permissions import SecurityPolicyError



def _catalog(path):
    catalog = SkillCatalog()
    catalog.add_search_path(path=str(path))
    return catalog

def _agent(fn):
    model = MockModel(
        [
            ModelResponse(content="", tool_calls=[ToolCall(name=fn.__name__, arguments={"path": "x"})]),
            ModelResponse(content="done", tool_calls=[]),
        ]
    )
    return Agent(request=AgentRequest(agent_name="probe", instructions="sys", tools=[tool(fn)], max_turns=4, model_provider=host_model(model)))


def _tool_messages(result):
    return [message.content for message in result.history if message.role == "tool"]


async def test_sync_tool_exception_becomes_tool_execution_error_and_run_continues():
    def read_file(path: str) -> str:
        """Read a file."""
        raise ValueError(f"no such file {path!r}\nsecond line")

    result = await _agent(read_file).run_async("go")
    assert result.content == "done"
    assert _tool_messages(result) == ["Error executing tool 'read_file': no such file 'x'\nsecond line"]


async def test_async_tool_exception_becomes_tool_execution_error_and_run_continues():
    async def read_async(path: str) -> str:
        """Read a file asynchronously."""
        raise KeyError(path)

    result = await _agent(read_async).run_async("go")
    assert result.content == "done"
    assert _tool_messages(result) == ["Error executing tool 'read_async': 'x'"]


async def test_policy_exception_from_a_tool_still_ends_the_run():
    def guarded(path: str) -> str:
        """Blocked tool."""
        raise SecurityPolicyError("blocked by policy")

    with pytest.raises(SecurityPolicyError, match="blocked by policy"):
        await _agent(guarded).run_async("go")


async def test_skill_tool_failure_is_shown_to_the_model(tmp_path):
    from ish import SkillCatalog

    (tmp_path / "a").mkdir()
    (tmp_path / "a" / "SKILL.md").write_text("---\nname: a\ndescription: A skill\n---\nbody\n", encoding="utf-8", newline="")
    model = MockModel(
        [
            ModelResponse(content="", tool_calls=[ToolCall(name="activate_skill", arguments={"name": "missing"})]),
            ModelResponse(content="done", tool_calls=[]),
        ]
    )
    result = await Agent(request=AgentRequest(agent_name="skills", model_provider=host_model(model), skill_catalog_handle=_catalog(tmp_path))).run_async("go")
    assert result.content == "done"
    assert _tool_messages(result) == ["Error executing tool 'activate_skill': Skill 'missing' not found"]
