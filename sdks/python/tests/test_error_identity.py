"""Typed errors generated from the Rust error-code catalogue, the host error as the cause of a failed call, the kernel's
failure report, the Rust default trace id and agent.host_runner.prepare warnings."""
from ish import AgentRequest

import builtins
import json
import re
import warnings
from pathlib import Path

import pytest
from mock_model import host_model, host_of, MockModel

from ish import (
    A2ARouter,
    Agent,
    ApprovalRequiredError,
    BudgetExceededError,
    DurableWorkflow,
    ModelResponse,
    ToolCall,
    _ish_core,
    tool,
)
from ish import _kernel, errors
from ish.errors import HostCallbackFailedError, IshError
from ish.integrations.persistence import PersistenceStore, TransactionalSideEffect

CATALOGUE = json.loads(
    (Path(__file__).resolve().parents[3] / "crates/ish-core/schemas/error-codes.json").read_text()
)


class Boom(Exception):
    pass


# ---- the caller gets the typed error of the envelope's code; its cause is the host error ----------------------------


async def test_a_failing_workflow_step_raises_the_typed_error_caused_by_the_steps_exception(tmp_path):
    original = Boom("step failed")

    async def broken(_state):
        raise original

    logger = PersistenceStore(path=str(tmp_path / "wf.db"))
    workflow = DurableWorkflow("identity", persistence=logger).entry("broken")
    workflow.add_step("broken", broken).add_edge("broken", "END")
    try:
        with pytest.raises(HostCallbackFailedError) as raised:
            await workflow.run_async({})
        assert raised.value.__cause__ is original
        assert str(raised.value) == "step failed"
    finally:
        logger.close()


async def test_a_failing_a2a_endpoint_handler_chains_the_handlers_own_exception():  # Rust calls the endpoint handler
    original = Boom("endpoint failed")

    async def handler(_message):
        raise original

    router = A2ARouter()
    router.register_endpoint("worker", handler)
    try:
        with pytest.raises(HostCallbackFailedError) as raised:
            await router.request_async(sender="client", recipient="worker", action="run", payload={})
        assert raised.value.__cause__ is original
    finally:
        router.close()


async def test_a_failing_transactional_side_effect_raises_the_callbacks_own_exception():
    original = Boom("side effect failed")

    def execute(_arguments):
        raise original

    logger = PersistenceStore()
    try:
        with pytest.raises(IshError) as raised:
            await TransactionalSideEffect(logger).execute_async(
                intent_id="intent_identity", step_id="step_1", idempotency_key="key_identity", tool_name="wire",
                arguments={}, capability_tier="StableIdempotency", execute=execute,
            )
        assert raised.value.__cause__ is original
    finally:
        logger.close()


async def test_a_failing_host_model_raises_the_typed_error_caused_by_the_models_exception():
    original = Boom("model failed")

    class Model:
        async def generate_async(self, messages, tools=None, chunks=None):
            raise original

    with pytest.raises(IshError) as raised:
        await Agent(request=AgentRequest(model_provider=host_model(Model()))).run_async("hi")
    assert raised.value is not original
    assert raised.value.__cause__ is original
    assert raised.value.code is not None


async def test_a_tool_failure_shown_to_the_model_is_not_raised():
    @tool
    async def flaky(value: str) -> str:
        """Always fails."""
        raise Boom("recovered")

    model = MockModel([
        ModelResponse(tool_calls=[ToolCall(id="c1", name="flaky", arguments={"value": "v"})]),
        ModelResponse(content="done"),
    ])
    assert (await Agent(request=AgentRequest(model_provider=host_model(model), tools=[flaky])).run_async("go")).content == "done"
    assert model.call_history[1][-1].content == "Error executing tool 'flaky': recovered"


async def test_a_host_tool_raising_approval_required_pauses_the_run_with_rusts_text():
    original = ApprovalRequiredError("needs sign-off", {"reason": "needs sign-off"})

    @tool
    async def ship(value: str) -> str:
        """Ship."""
        raise original

    model = MockModel([ModelResponse(tool_calls=[ToolCall(id="c1", name="ship", arguments={"value": "x"})])])
    with pytest.raises(ApprovalRequiredError) as raised:
        await Agent(request=AgentRequest(model_provider=host_model(model), tools=[ship])).run_async("go")
    assert str(raised.value) == "Approval required: needs sign-off"
    assert raised.value.code == "approval_required"
    assert raised.value.__cause__ is original


# ---- typed errors -------------------------------------------------------------------------------------------------


async def test_approval_required_carries_rusts_details():
    @tool(requires_approval=True)
    async def restart(cluster: str) -> str:
        """Restart a cluster."""
        return "restarted"

    model = MockModel([ModelResponse(tool_calls=[ToolCall(id="c1", name="restart", arguments={"cluster": "prod"})])])
    agent = host_of(Agent(request=AgentRequest(agent_name="ops", model_provider=host_model(model), tools=[restart])))
    agent.runner.source_data = {"ticket": "T-1"}
    with pytest.raises(ApprovalRequiredError) as raised:
        await agent.run_async("restart prod")
    error = raised.value
    assert str(error) == "Approval required: Action 'restart' requires manual approval"
    assert error.reason == "Action 'restart' requires manual approval"
    assert error.snapshot_id.startswith("snap_")
    assert (error.action["name"], error.action["arguments"], error.action["id"]) == ("restart", {"cluster": "prod"}, "c1")
    assert [message["role"] for message in error.history][-2:] == ["user", "assistant"]
    assert error.history[-1]["tool_calls"][0]["name"] == "restart"
    assert error.source_data == {"ticket": "T-1"}
    assert error.inherited_source_data == {}
    assert error.code == "approval_required"


async def test_budget_exceeded_is_the_typed_budget_error_with_rusts_text():
    model = MockModel([{"content": "over", "prompt_tokens": 400, "completion_tokens": 200}])
    with pytest.raises(BudgetExceededError) as raised:
        await Agent(request=AgentRequest(model_provider=host_model(model), max_total_tokens=100, on_budget_exceeded="raise")).run_async("spend")
    assert (raised.value.reason, raised.value.total_tokens) == ("Token budget of 100 exceeded", 600)
    assert str(raised.value) == "Budget exceeded: Token budget of 100 exceeded (tokens: 600, cost: $0.0050)"
    assert raised.value.code == "budget_exceeded"
    assert raised.value.details["total_tokens"] == 600


def _types():
    types = {}
    for code, entry in CATALOGUE["codes"].items():
        types.setdefault(entry["type"], (code, entry))
    return types


@pytest.mark.parametrize("code", sorted(CATALOGUE["codes"]))
def test_every_catalogue_code_raises_its_generated_class_with_code_and_details(code):
    entry = CATALOGUE["codes"][code]
    details = {"callback_id": 7, "callback_kind": "tool", "callback_name": "t"}
    with pytest.raises(IshError) as raised:
        _kernel.unwrap(json.dumps({"ok": False, "error": "failed", "code": code, "details": details}))
    error = raised.value
    assert type(error) is getattr(errors, entry["type"] + "Error")
    assert (str(error), error.code, error.details, error.callback_id) == ("failed", code, details, 7)
    builtin = entry.get("python_builtin")
    assert builtin is None or isinstance(error, getattr(builtins, builtin))


@pytest.mark.parametrize("type_name", sorted(_types()))
def test_every_class_has_the_host_constructor_and_typed_accessors(type_name):
    code, entry = _types()[type_name]
    cls = getattr(errors, type_name + "Error")
    details = {name: f"v_{name}" for name in entry.get("details", {})}
    error = cls("m", details)
    assert (str(error), error.code, error.details) == ("m", code, details)
    member = {"message": "detail_message"}  # a detail named like a member of the error
    assert all(getattr(error, member.get(name, name)) == value for name, value in details.items())
    cause = ValueError("root")
    assert cls("m", details, cause).__cause__ is cause
    assert cls("m").details == {} and cls("m").callback_id is None


def test_an_envelope_without_a_code_is_the_base_error():
    with pytest.raises(IshError) as raised:
        _kernel.unwrap('{"ok": false, "error": "plain"}')
    assert type(raised.value) is IshError and raised.value.code is None


def test_the_kernel_reports_a_host_failure_as_json():
    assert json.loads(_kernel.report(ValueError("bad"))) == {"type": "ValueError", "message": "bad"}
    report = json.loads(_kernel.report(ApprovalRequiredError("m", {"reason": "r"})))
    assert report == {"type": "ApprovalRequiredError", "message": "m", "code": "approval_required", "details": {"reason": "r"}}


def test_old_names_are_the_generated_classes():
    from ish.primitives.permissions import DataPlanePolicyViolationError, MissingHandleError, SecurityPolicyError

    assert BudgetExceededError is errors.BudgetExceededError
    assert (SecurityPolicyError, MissingHandleError) == (errors.SecurityPolicyError, errors.MissingHandleError)
    assert issubclass(DataPlanePolicyViolationError, PermissionError) and issubclass(MissingHandleError, KeyError)
    assert str(MissingHandleError("not quoted")) == "not quoted"


# ---- trace id and prepare warnings -------------------------------------------------------------------------------


async def test_the_default_trace_id_is_rusts_format():
    result = await Agent(request=AgentRequest(model_provider=host_model(MockModel([{"content": "ok"}])))).run_async("hi")
    assert re.fullmatch(r"tr_[0-9a-f]{32}", result.trace_id)


def test_a_wrong_typed_config_json_configures_nothing_and_warns():
    class Model:
        def generate(self, messages, tools=None, chunks=None, **kwargs):
            return ModelResponse(content="ok")

    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        runner = _ish_core.NativeRunner(host_model(Model()), [], config_json='{"max_turns": "x", "temperature": 0.1}')
    assert [str(w.message) for w in caught] == ["config_text was ignored: max_turns has the wrong JSON type"]
    assert "temperature" not in runner._request
    assert runner.run_sync({"trace_id": "t", "system_prompt": "s", "user_prompt": "u"})["content"] == "ok"
