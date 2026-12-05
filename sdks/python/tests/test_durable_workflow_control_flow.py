import asyncio

from ish import Condition, DurableWorkflow, SQLiteLogger, Workflow


def test_conditions_and_workflow_alias():
    assert Condition.eq("score", 2) == {"op": "eq", "path": "score", "value": 2}
    assert Condition.exists("answer") == {"op": "exists", "path": "answer"}
    assert Condition.all(Condition.gt("score", 0), Condition.lt("score", 5)) == {
        "all": [
            {"op": "gt", "path": "score", "value": 0},
            {"op": "lt", "path": "score", "value": 5},
        ]
    }
    from ish.primitives.base import Workflow as BaseWorkflow

    assert Workflow is BaseWorkflow


def test_durable_workflow_runs_callbacks_and_reuses_caller_owned_persistence():
    async def run_case():
        store = SQLiteLogger(wal_mode="Memory")
        wf = DurableWorkflow(
            workflow_id="python-durable-control-flow",
            entry="start",
            persistence=store,
        )
        wf.add_step("start", "echo").add_edge("start", "END")
        calls = []

        async def step(name, state):
            calls.append(name)
            return {"value": state["value"] + 1}

        try:
            assert wf.validate() == {"valid": True, "node_count": 1, "max_steps": 50}
            result = await wf.run({"value": 41}, step)
            assert result["status"] == "completed"
            assert result["state"] == {"value": 42}
            assert calls == ["echo"]
            assert await store.get_workflow_steps("python-durable-control-flow")
        finally:
            await wf.close()
            assert not store._closed
            await store.close()

    asyncio.run(run_case())


def test_durable_workflow_map_fanout_reducers_and_bounded_loop():
    async def run_case():
        store = SQLiteLogger(wal_mode="Memory")
        wf = DurableWorkflow(
            workflow_id="python-durable-fanout", entry="start", persistence=store
        ).max_steps(24)
        wf.add_step("start", "noop")
        wf.add_map_step("map", "map_item", "items", "mapped", max_concurrency=2)
        wf.add_step("fork", "noop").add_step("branch_a", "branch_a").add_step("branch_b", "branch_b")
        wf.add_join_step("join", "noop").add_step("draft", "draft").add_step("verify", "noop")
        wf.add_edge("start", "map").add_edge("map", "fork")
        wf.add_parallel("fork", "branch_a", "branch_b")
        wf.add_edge("branch_a", "join").add_edge("branch_b", "join").add_edge("join", "draft")
        wf.add_edge("draft", "verify")
        wf.add_conditional("verify", [{"when": Condition.lt("score", 0.8), "to": "draft"}], "END")
        wf.set_reducer("ordered", "append").set_reducer("sum", "sum")
        calls = []
        active, maximum = 0, 0

        async def step(name, state):
            nonlocal active, maximum
            calls.append(name)
            if name == "map_item":
                active += 1
                maximum = max(maximum, active)
                try:
                    await asyncio.sleep(0.002)
                    return state["item"]
                finally:
                    active -= 1
            if name == "branch_a": return {"ordered": ["a"], "sum": 1}
            if name == "branch_b": return {"ordered": ["b"], "sum": 2}
            if name == "draft": return {"score": state.get("score", 0) + 0.4}
            return {}

        result = await wf.run({"items": ["first", "second", "third"], "score": 0}, handler=step)
        assert result["status"] == "completed"
        assert result["state"]["mapped"] == ["first", "second", "third"]
        assert result["state"]["ordered"] == ["a", "b"]
        assert result["state"]["sum"] == 3
        assert result["state"]["score"] == 0.8
        assert calls.count("map_item") == 3 and maximum <= 2
        await wf.close()
        await store.close()

    asyncio.run(run_case())


def test_per_step_async_callbacks_keep_caller_loop_and_accept_one_argument():
    async def run_case():
        lock = asyncio.Lock()
        active = 0
        maximum = 0
        store = SQLiteLogger(wal_mode="Memory")
        workflow = DurableWorkflow(
            workflow_id="python-one-arg-async-steps", entry="start", persistence=store
        )

        async def start(_payload):
            return {"items": list(range(8))}

        async def map_item(payload):
            nonlocal active, maximum
            async with lock:
                active += 1
                maximum = max(maximum, active)
            try:
                await asyncio.sleep(0.002)
                return payload["item"] * 2
            finally:
                async with lock:
                    active -= 1

        async def join(payload):
            return {"count": len(payload["mapped"])}

        async def fork(_payload):
            return {}

        async def branch(_payload):
            return {}

        workflow.add_step("start", start)
        workflow.add_map_step("map", map_item, "items", "mapped", max_concurrency=4)
        workflow.add_step("fork", fork)
        workflow.add_step("left", branch)
        workflow.add_step("right", branch)
        workflow.add_join_step("join", join)
        workflow.add_edge("start", "map").add_edge("map", "fork")
        workflow.add_parallel("fork", "left", "right")
        workflow.add_edge("left", "join").add_edge("right", "join").add_edge("join", "END")
        try:
            result = await workflow.run({})
            assert result["state"]["mapped"] == [0, 2, 4, 6, 8, 10, 12, 14]
            assert result["state"]["count"] == 8
            assert maximum == 4
        finally:
            await workflow.close()
            await store.close()

    asyncio.run(run_case())
