"""Runtime contracts of the generated Python SDK: persistence resolution, awaited callbacks, cancellation, runner
options and tool-error reporting."""
from mock_model import host_model
from ish import AgentRequest
import json

import ish
import ish.integrations.persistence as persistence_module
from ish.errors import IshError, RevisionConflictError
from ish import Agent, MetricsInterceptor, PersistenceStore
from ish.primitives.types import ModelResponse


def test_metrics_interceptor_errors_count():
    with MetricsInterceptor() as metrics:
        assert metrics.errors_count() == 0


def test_resolve_persistence_opens_stores_through_rust_persistence_resolve(tmp_path, monkeypatch):
    import pytest

    from ish import _ish_core

    seen = []
    call = _ish_core._call
    monkeypatch.setattr(_ish_core, "_call", lambda op, *rest: seen.append(op) or call(op, *rest))
    memory = ish.resolve_persistence(None)
    assert isinstance(memory, PersistenceStore) and memory.wal_mode() == "Memory"
    dsn = ish.resolve_persistence(f"sqlite:///{tmp_path}/dsn.db")
    assert dsn.wal_mode() != "Memory"
    assert (tmp_path / "dsn.db").exists()
    assert seen.count("persistence.resolve") == 2
    logger = PersistenceStore(path=":memory:")
    assert ish.resolve_persistence(logger) is logger
    with pytest.raises(NotImplementedError, match="postgres"):
        persistence_module.resolve_persistence("postgres://db/traces")
    (tmp_path / "file").write_text("")
    with pytest.raises(RuntimeError, match="cannot create SQLite directory"):  # a store Rust cannot open
        persistence_module.resolve_persistence(str(tmp_path / "file" / "dir" / "x.db"))


async def test_workflow_steps_returning_awaitables_are_awaited():
    import math

    import pytest

    from ish import DurableWorkflow

    class CallableStep:
        async def __call__(self, state):
            return {**state, "a": 1}

    async def later(state):
        return {**state, "l": 1}

    async def run(step, state):
        workflow = DurableWorkflow("wf-compat", path=":memory:")
        workflow.add_step("only", step).entry("only").add_edge("only", "END")
        try:
            return (await workflow.run_async(state))["state"]
        finally:
            workflow.close()

    assert await run(CallableStep(), {"x": 0}) == {"a": 1, "x": 0}
    assert await run(lambda state: later(state), {"x": 0}) == {"l": 1, "x": 0}
    # 0.1.2 converted NaN and infinity to null
    assert await run(lambda state: {"n": math.nan, "i": [math.inf]}, {}) == {"n": None, "i": [None]}
    # A graph node that returns no object leaves the state unchanged (Rust graph semantics).
    assert await run(lambda state: None, {"x": 0}) == {"x": 0}
    assert await run(lambda state: [1], {"x": 0}) == {"x": 0}


async def test_custom_model_response_fields_are_coerced():
    import math
    from types import SimpleNamespace

    class Once:
        def __init__(self, response):
            self.response = response

        async def generate_async(self, messages, tools=None, chunks=None, **kwargs):
            return self.response

    async def run(**fields):
        return await Agent(request=AgentRequest(model_provider=host_model(Once(SimpleNamespace(tool_calls=[], **fields))))).run_async("hi")

    result = await run(content="x", prompt_tokens=2.0, completion_tokens=3)
    assert (result.content, result.prompt_tokens, result.completion_tokens) == ("x", 0, 3)
    assert (await run(content="x", prompt_tokens=-1, completion_tokens=True)).completion_tokens == 1
    for cost in (math.nan, -1.0, "1.5"):
        assert (await run(content="x", estimated_cost_usd=cost)).content == "x"
    assert (await run(content=5)).content == ""
    assert (await run(content="x", provider="", model=5)).content == "x"
    assert (await Agent(request=AgentRequest(model_provider=host_model(Once(SimpleNamespace())))).run_async("hi")).content == ""


async def test_cancelling_a_sandbox_command_kills_the_process(tmp_path):
    import asyncio
    import os

    import pytest

    from ish import LocalSandbox, ProcessSandbox

    if os.name != "posix":
        pytest.skip("POSIX shell command")
    for index, cls in enumerate((LocalSandbox, ProcessSandbox)):
        root = tmp_path / str(index)
        root.mkdir()
        with pytest.raises(asyncio.TimeoutError):
            await asyncio.wait_for(cls(str(root)).execute("sleep 1.5; touch marker"), 0.3)
        await asyncio.sleep(1.8)
        assert not (root / "marker").exists(), cls.__name__
    assert "hi" in await ProcessSandbox(str(tmp_path)).execute("echo hi")


async def test_invalid_lifecycle_observers_raise_value_error():
    import pytest

    class Model:
        async def generate_async(self, messages, tools=None, chunks=None, **kwargs):
            return ModelResponse(content="ok")

    with pytest.raises(ValueError, match="Invalid lifecycle_observers configuration"):
        await Agent(request=AgentRequest(model_provider=host_model(Model()), lifecycle_observers=[{"handle": "x"}])).run_async("hi")


class _OneToolCallModel:
    def __init__(self):
        self.turn = 0

    def generate(self, messages, tools=None, chunks=None, **kwargs):
        from types import SimpleNamespace

        self.turn += 1
        if self.turn == 1:
            return SimpleNamespace(content=None, tool_calls=[SimpleNamespace(id="c1", name="t", arguments={})])
        tool_messages = [m for m in messages if getattr(m, "role", None) == "tool"]
        return SimpleNamespace(content="final:" + str(tool_messages[-1].content), tool_calls=[])


class _CallableTool:
    name, description = "t", "d"

    def __init__(self, fn):
        self.fn = fn

    def __call__(self, **kwargs):
        return self.fn(**kwargs)


def test_native_runner_async_tool_failure_and_non_string_result_are_recoverable():
    import pytest

    from ish._ish_core import NativeRunner

    async def fails():
        raise ValueError("boom")

    result = NativeRunner(host_model(_OneToolCallModel()), [_CallableTool(fails)]).run_sync({"trace_id": "tr", "system_prompt": "sys", "user_prompt": "hi"})
    assert result["content"] == "final:Error executing tool 't': boom"
    result = NativeRunner(host_model(_OneToolCallModel()), [_CallableTool(lambda: 42)]).run_sync({"trace_id": "tr", "system_prompt": "sys", "user_prompt": "hi"})
    assert result["content"] == "final:Error executing tool 't': tool result must be a string, not number"

    def raises():
        raise KeyError("k")

    # Any plain tool exception is reported to the model, not fatal.
    result = NativeRunner(host_model(_OneToolCallModel()), [_CallableTool(raises)]).run_sync({"trace_id": "tr", "system_prompt": "sys", "user_prompt": "hi"})
    assert result["content"] == "final:Error executing tool 't': 'k'"


async def test_native_runner_sync_run_on_the_loop_refuses_an_async_tool_with_rusts_coded_error():
    import pytest

    from ish._ish_core import NativeRunner, _call_context
    from ish.errors import AsyncHandlerInSyncCallError

    async def inner():
        return "x"

    runner = NativeRunner(host_model(_OneToolCallModel()), [_CallableTool(lambda: inner())])
    with pytest.raises(AsyncHandlerInSyncCallError) as raised:  # on the event-loop thread: the async tool is refused, never a deadlock
        _call_context(True).run(runner.run_sync, {"trace_id": "tr", "system_prompt": "sys", "user_prompt": "hi"})  # as Runner.run
    assert raised.value.code == "async_handler_in_sync_call"


def test_event_bus_and_wal_logger_accept_payload_text_verbatim():
    import pytest

    from ish import EventBus
    from ish._ish_core import NativeSqliteWalLogger

    bus = EventBus()
    subscription = bus.subscribe(pattern="a.*")
    bus.publish("a.b", payload_text='{"x": 1}')
    bus.publish("a.c", payload_text="hello")
    assert len(bus.publish_batch([{"topic": "a.d", "payload_text": "plain"}])) == 1
    assert bus.poll(subscription)["messages"] == ['{"x": 1}', "hello", "plain"]

    logger = NativeSqliteWalLogger(mode="Memory")
    logger.save_snapshot("s", '{"a": 1}')
    logger.save_snapshot("bad", "{bad")
    assert logger.get_snapshot("s") == '{"a": 1}'
    assert logger.get_snapshot("bad") == "{bad"
    logger.log_span("p", "t", "n", "tool", "hello")
    assert logger.list_spans("t")[0][4] == "hello"
    logger.save_session_message("x", "user", "hi", "{bad")
    assert logger.get_session_messages("x")[0][2] == "{bad"


def test_context_store_delete_agent_tool_specs_and_extract_structured_json():
    import pytest

    from ish._ish_core import NativeContextStore, extract_structured_json_py

    store = NativeContextStore()
    store.set("k", json.dumps("v"))
    store.set("k", json.dumps("v2"))
    with pytest.raises(RevisionConflictError, match="Conflict on key 'k'"):
        store.delete("k", "a", 1)
    assert store.delete("k") == 2
    with pytest.raises(IshError, match="Key 'k' not found in context store"):
        store.delete("k")
    store.set("j", json.dumps("v"))
    assert store.delete_with_occ("j", expected_rev=1) == 1
    assert [t["name"] for t in json.loads(store.agent_tool_specs_json(False))][:2] == ["blackboard", "write_context"]
    assert len(json.loads(store.agent_tool_specs_json(True))) == 9
    assert extract_structured_json_py('x ```json\n{"a": 1}\n``` y') == '{"a": 1}'
    with pytest.raises(IshError, match="response does not contain a JSON object or array"):
        extract_structured_json_py("nothing")


def test_native_runner_config_text_and_max_turns():
    import pytest

    from ish._ish_core import NativeRunner

    class Model:
        def generate(self, messages, tools=None, chunks=None, **kwargs):
            from types import SimpleNamespace

            return SimpleNamespace(content="ok", tool_calls=[])

    assert NativeRunner(host_model(Model()), [], config_json="{bad").run_sync({"trace_id": "t", "system_prompt": "s", "user_prompt": "u"})["content"] == "ok"
    assert NativeRunner(host_model(Model()), [], config_json="[1]").run_sync({"trace_id": "t", "system_prompt": "s", "user_prompt": "u"})["content"] == "ok"
    assert NativeRunner(host_model(Model()), [], max_turns=0).run_sync({"trace_id": "t", "system_prompt": "s", "user_prompt": "u"})["content"] == ""
    with pytest.raises(ValueError, match="non-negative integer"):
        NativeRunner(host_model(Model()), [], max_turns=-1)


async def test_agent_max_turns_zero_runs_no_model_turn():
    class Model:
        async def generate_async(self, messages, tools=None, chunks=None, **kwargs):
            return ModelResponse(content="ok")

    assert (await Agent(request=AgentRequest(model_provider=host_model(Model()), max_turns=0)).run_async("hi")).content == ""


def test_native_wal_logger_stays_usable_after_close_and_runner_tools_last_wins():
    from types import SimpleNamespace

    from ish._ish_core import NativeRunner, NativeSqliteWalLogger

    logger = NativeSqliteWalLogger(mode="Memory")
    logger.save_snapshot("s", '{"a": 1}')
    logger.close()
    logger.close()
    logger.save_snapshot("t", "{}")
    assert logger.get_snapshot("s") == '{"a": 1}'

    class Model:
        def generate(self, messages, tools=None, chunks=None, **kwargs):
            return SimpleNamespace(content="ok", tool_calls=[])

    class Tool:
        name, description = "t", "d"

        def __call__(self, **kwargs):
            return "x"

    assert NativeRunner(host_model(Model()), [Tool(), Tool()]).run_sync({"trace_id": "t", "system_prompt": "s", "user_prompt": "u"})["content"] == "ok"


async def test_invalid_on_budget_exceeded_is_ignored():
    class Model:
        async def generate_async(self, messages, tools=None, chunks=None, **kwargs):
            return ModelResponse(content="done")

    assert (await Agent(request=AgentRequest(model_provider=host_model(Model()), on_budget_exceeded="warn", max_total_tokens=1)).run_async("hi")).content == "done"


def test_workflow_callback_step_finish_with_a_bad_status_is_a_value_error():
    import pytest

    from ish._ish_core import NativeSqliteWalLogger

    logger = NativeSqliteWalLogger(mode="Memory")
    with pytest.raises(ValueError, match="status must be completed or failed"):
        logger.finish_host_callback_step("wf", "step", "k", "{}", "bogus")


async def test_workflow_step_result_set_is_rejected_by_json_marshalling():
    import pytest

    from ish import DurableWorkflow

    workflow = DurableWorkflow("wf-set", path=":memory:")
    workflow.add_step("only", lambda state: {"s": {1}}).entry("only").add_edge("only", "END")
    with pytest.raises(IshError, match="set is not JSON serializable"):
        await workflow.run_async({"x": 0})
    workflow.close()
