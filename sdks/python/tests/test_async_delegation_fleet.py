import asyncio

import pytest

from ish import AsyncDelegationFleet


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

        await asyncio.gather(*list(fleet._tasks.values()))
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
        assert all(tool.parameters_schema for tool in tools)
    finally:
        asyncio.run(fleet.close())
