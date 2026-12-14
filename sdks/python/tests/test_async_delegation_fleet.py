from mock_model import host_model
from ish import AgentRequest
import asyncio

import pytest

from ish import AsyncDelegationFleet
from ish.errors import IshError


@pytest.mark.asyncio
async def test_fleet_routes_job_actions_and_callback_results_through_rust():
    async def worker(prompt: str) -> str:
        return f"finished:{prompt}"

    async with AsyncDelegationFleet({"worker": worker}) as fleet:
        tools = {item.name: item for item in fleet.get_tools()}
        launch_text = await tools["launch_subagent"](
            subagent_name="worker", prompt="fixture"
        )
        assert "launched in background" in launch_text
        job_id = launch_text.split("job_id: '", 1)[1].split("'", 1)[0]

        assert (await fleet.drain_async(5))["idle"] is True
        jobs_text = await tools["list_subagents"]()
        assert "COMPLETED" in jobs_text
        completed = await tools["check_subagent"](job_id=job_id)
        assert "finished:fixture" in completed

        unknown_text = await tools["launch_subagent"](
            subagent_name="missing", prompt="fixture"
        )
        assert "Unknown subagent 'missing'" in unknown_text


def test_fleet_tool_descriptors_come_from_rust():
    fleet = AsyncDelegationFleet()
    try:
        tools = fleet.get_tools()
        assert [tool.name for tool in tools] == [
            "launch_subagent",
            "check_subagent",
            "update_subagent",
            "cancel_subagent",
            "list_subagents",
            "reconcile_subagent",
        ]
        assert all(tool.parameters for tool in tools)
    finally:
        asyncio.run(fleet.close_async())


@pytest.mark.asyncio
async def test_launch_get_list_and_drain_run_jobs_on_the_callers_loop():
    loop = asyncio.get_running_loop()
    seen_loops = []

    async def worker(prompt: str) -> str:
        seen_loops.append(asyncio.get_running_loop())
        await asyncio.sleep(0.01)
        return prompt.upper()

    async with AsyncDelegationFleet({"worker": worker}) as fleet:
        launched = fleet.launch("worker", "one")
        assert launched["job"]["status"] == "running"
        job_id = launched["job"]["job_id"]
        assert (await fleet.drain_async(5)) == {"idle": True, "running": 0}
        job = fleet.get(job_id)
        assert job["status"] == "completed" and job["result"] == "ONE"
        assert [item["job_id"] for item in fleet.list()] == [job_id]
        assert fleet.get("missing") is None
        assert seen_loops == [loop]
        with pytest.raises(Exception, match="Unknown subagent"):
            fleet.launch("nobody", "x")


@pytest.mark.asyncio
async def test_cancel_cancels_the_callback_task_and_records_the_job_cancelled():
    started, observed = asyncio.Event(), asyncio.Event()

    async def slow(prompt: str) -> str:
        started.set()
        try:
            await asyncio.sleep(30)
        except asyncio.CancelledError:
            observed.set()
            raise
        return "never"

    async with AsyncDelegationFleet({"slow": slow}) as fleet:
        job_id = fleet.launch("slow", "p")["job"]["job_id"]
        await asyncio.wait_for(started.wait(), 5)
        cancelled = fleet.cancel(job_id)
        assert cancelled["job"]["status"] == "cancelled"
        await asyncio.wait_for(observed.wait(), 5)
        assert (await fleet.drain_async(5))["idle"] is True
        assert fleet.get(job_id)["status"] == "cancelled"


@pytest.mark.asyncio
async def test_close_cancels_running_jobs_and_register_subagent_adds_a_handler():
    observed = asyncio.Event()

    async def slow(prompt: str) -> str:
        try:
            await asyncio.sleep(30)
        except asyncio.CancelledError:
            observed.set()
            raise
        return "never"

    fleet = AsyncDelegationFleet()
    fleet.register_subagent("slow", slow)
    fleet.register_subagent("sync", lambda prompt: f"sync:{prompt}")
    with pytest.raises(IshError, match="subagent callback must be callable") as refused:
        fleet.register_subagent("bad", "not callable")
    assert refused.value.code == "invalid_argument"
    with pytest.raises(IshError, match="subagent name must not be blank"):
        fleet.register_subagent("", lambda prompt: prompt)
    done = fleet.launch("sync", "x")["job"]["job_id"]
    await fleet.drain_async(5)
    assert fleet.get(done)["result"] == "sync:x"
    running = fleet.launch("slow", "p")["job"]["job_id"]
    await asyncio.sleep(0.05)
    await fleet.close_async()
    await fleet.close_async()  # idempotent
    await asyncio.wait_for(observed.wait(), 5)
    with pytest.raises(IshError, match="Invalid async fleet handle"):
        fleet.launch("slow", "again")
    del running


@pytest.mark.asyncio
async def test_a_failing_callback_fails_its_job():
    async def broken(prompt: str) -> str:
        raise RuntimeError("boom")

    async with AsyncDelegationFleet({"broken": broken}) as fleet:
        job_id = fleet.launch("broken", "p")["job"]["job_id"]
        await fleet.drain_async(5)
        job = fleet.get(job_id)
        assert job["status"] == "failed" and "boom" in job["error"]


@pytest.mark.asyncio
async def test_fleet_tools_work_inside_an_agent_run():
    from mock_model import MockModel

    from ish import Agent
    from ish.primitives.types import ModelResponse, ToolCall

    async def worker(prompt: str) -> str:
        return f"worked:{prompt}"

    async with AsyncDelegationFleet({"worker": worker}) as fleet:
        model = MockModel(
            [
                ModelResponse(
                    content="delegating",
                    tool_calls=[ToolCall(name="launch_subagent", arguments={"subagent_name": "worker", "prompt": "task"})],
                ),
                ModelResponse(content="done", tool_calls=[]),
            ]
        )
        result = await Agent(request=AgentRequest(model_provider=host_model(model), tools=fleet.get_tools())).run_async("go")
        assert result.content == "done"
        assert (await fleet.drain_async(5))["idle"] is True
        (job,) = fleet.list()
        assert job["status"] == "completed" and job["result"] == "worked:task"
