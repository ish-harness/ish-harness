"""PersistenceStore: the generated facade over Rust's persistence handle (SQLite WAL or a host StorageConnector)."""
from ish import AgentRequest
from mock_model import host_model, host_of, MockModel
import asyncio
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import pytest

from ish import (
    Agent,
    IshClient,
    DurableWorkflow,
    ModelResponse,
    PersistenceStore,
)
from ish.errors import AsyncHandlerInSyncCallError, InvalidArgumentError, IshError
from ish.integrations.persistence import TransactionalSideEffect


async def execute_transactional_side_effect(logger, *, execute_fn, status_fn=None, **request):
    """One side effect through the generated TransactionalSideEffect facade."""
    return await TransactionalSideEffect(logger).execute_async(**request, execute=execute_fn, status_lookup=status_fn)


def _intent(intent_id, step_id, key, tool, arguments_json="{}", tier="StableIdempotency"):
    return {"intent_id": intent_id, "step_id": step_id, "idempotency_key": key, "tool_name": tool,
            "arguments_json": arguments_json, "capability_tier": tier}


class _MemoryConnector:
    def __init__(self):
        self.rows = {}
        self.query_calls = []

    def get(self, collection, key):
        return self.rows.get((collection, key))

    def put(self, collection, key, record):
        self.rows[(collection, key)] = record

    def put_if(self, collection, key, record, expected_revision):
        old = self.rows.get((collection, key))
        if expected_revision is None:
            if old is not None:
                return False
        elif old is None or old.get("revision") != expected_revision:
            return False
        self.rows[(collection, key)] = record
        return True

    def query(self, collection, filters, order_by, descending, limit):
        self.query_calls.append(collection)
        rows = [row for (name, _), row in self.rows.items() if name == collection and all(row.get(k) == v for k, v in filters.items())]
        if order_by:
            rows.sort(key=lambda row: row.get(order_by), reverse=descending)
        return rows[:limit] if limit is not None else rows

    def delete(self, collection, key):
        return self.rows.pop((collection, key), None) is not None


def test_storage_connector_uses_rust_wal_operations():
    connector = _MemoryConnector()
    persistence = IshClient().open_storage_connector(connector, mode="Memory")
    try:
        persistence.start_trace(trace_id="connector-trace", agent_name="agent", input_prompt="hello", start_time=1.0)
        assert ("traces", "connector-trace") in connector.rows
        persistence.save_session_message(session_id="session", role="user", content="hello")
        assert len(persistence.get_session_messages(session_id="session")) == 1
    finally:
        persistence.close()


class _ScanConnector(_MemoryConnector):
    """Implements scan instead of query: Rust applies filters, ordering and limits."""

    query = None  # type: ignore[assignment]

    def __init__(self):
        super().__init__()
        self.scan_calls = []

    def scan(self, collection):
        self.scan_calls.append(collection)
        return [row for (name, _), row in self.rows.items() if name == collection]


class _AsyncScanConnector(_ScanConnector):
    async def scan(self, collection):
        await asyncio.sleep(0)
        return super().scan(collection)


class _RecordingQueryConnector(_MemoryConnector):
    def __init__(self):
        super().__init__()
        self.query_args = []

    def query(self, collection, filters, order_by, descending, limit):
        self.query_args.append((collection, filters, order_by, descending, limit))
        return super().query(collection, filters, order_by, descending, limit)


def _exercise_queries(persistence):
    for index in range(4):
        persistence.start_trace(trace_id=f"trace-{index}", agent_name="agent", input_prompt="hello", start_time=float(index))
        persistence.save_session_message(session_id="session-a", role="user", content=f"message-{index}")
    persistence.save_session_message(session_id="session-b", role="user", content="other")
    traces = [trace["trace_id"] for trace in persistence.list_traces(limit=2)]
    history = [message["content"] for message in persistence.get_session_messages(session_id="session-a")]
    return traces, history


def test_storage_connector_query_receives_pushdown_arguments():
    connector = _RecordingQueryConnector()
    persistence = IshClient().open_storage_connector(connector, mode="Memory")
    try:
        traces, history = _exercise_queries(persistence)
    finally:
        persistence.close()
    assert traces == ["trace-0", "trace-1"]
    assert history == ["message-0", "message-1", "message-2", "message-3"]
    assert ("traces", {}, "_sequence", False, 2) in connector.query_args
    assert ("session_messages", {"session_id": "session-a"}, None, False, None) in connector.query_args


@pytest.mark.parametrize("connector_type", [_ScanConnector, _AsyncScanConnector])
def test_scan_only_storage_connector_matches_query_pushdown(connector_type):
    reference = IshClient().open_storage_connector(_RecordingQueryConnector(), mode="Memory")
    connector = connector_type()
    persistence = IshClient().open_storage_connector(connector, mode="Memory")
    try:
        expected = _exercise_queries(reference)
        assert _exercise_queries(persistence) == expected
    finally:
        reference.close()
        persistence.close()
    assert "traces" in connector.scan_calls and "session_messages" in connector.scan_calls
    assert connector.query_calls == []


def test_storage_connector_without_query_or_scan_is_rejected_at_open():
    class Incomplete(_MemoryConnector):
        query = None  # type: ignore[assignment]

    with pytest.raises(InvalidArgumentError, match=r"query\(.*\) or scan\(collection\)"):
        IshClient().open_storage_connector(Incomplete(), mode="Memory")


def test_spans_by_trace_are_batched_by_rust_for_sqlite_and_connector(tmp_path):
    def populate(persistence):
        for trace_id in ("trace-b", "trace-a", "trace-empty"):
            persistence.start_trace(trace_id=trace_id, agent_name="agent")
        persistence.log_span("span-b-1", "trace-b", "tool", entity_type="tool", duration_ms=1.0)
        persistence.log_span("span-a-1", "trace-a", "model", entity_type="model", parent_span_id="span-b-1",
                             output={"answer": 42}, duration_ms=2.0)

    sqlite = PersistenceStore(path=str(tmp_path / "batch-spans.db"))
    connector_impl = _MemoryConnector()
    connector = IshClient().open_storage_connector(connector_impl, mode="Memory")
    try:
        populate(sqlite)
        populate(connector)

        sqlite_spans = sqlite.list_spans_by_trace()
        connector_impl.query_calls.clear()
        connector_spans = connector.list_spans_by_trace()

        assert sqlite_spans == connector_spans
        by_trace = {item["trace_id"]: item["spans"] for item in connector_spans}
        assert list(by_trace) == ["trace-b", "trace-a", "trace-empty"]
        assert connector_impl.query_calls == ["traces", "spans"]
        assert by_trace["trace-a"][0]["parent_span_id"] == "span-b-1"
        assert by_trace["trace-b"][0]["status"] == "completed"
        assert by_trace["trace-empty"] == []
    finally:
        sqlite.close()
        connector.close()


@pytest.mark.asyncio
async def test_async_storage_connector_powers_agent_and_durable_workflow():
    class AsyncConnector(_MemoryConnector):
        async def get(self, collection, key):
            await asyncio.sleep(0)
            return super().get(collection, key)

        async def put(self, collection, key, record):
            await asyncio.sleep(0)
            return super().put(collection, key, record)

        async def put_if(self, collection, key, record, expected_revision):
            await asyncio.sleep(0)
            return super().put_if(collection, key, record, expected_revision)

        async def query(self, collection, filters, order_by, descending, limit):
            await asyncio.sleep(0)
            return super().query(collection, filters, order_by, descending, limit)

    connector = AsyncConnector()
    persistence = IshClient().open_storage_connector(connector, mode="Memory")
    agent = Agent(request=AgentRequest(model_provider=host_model(MockModel([ModelResponse(content="connected")])), persistence_handle=persistence))
    workflow = DurableWorkflow("async-connector-workflow", persistence=persistence).entry("step")
    workflow.add_step("step", lambda state: {"result": state["value"]}).add_edge("step", "END")
    try:
        result = await agent.run_async("exercise async connector")
        assert result.content == "connected"
        workflow_result = await workflow.run_async({"value": 42})
        assert workflow_result["state"]["result"] == 42
        assert connector.rows
        with pytest.raises(AsyncHandlerInSyncCallError) as raised:  # the async connector cannot be served on the blocked loop
            persistence.list_traces(limit=10)
        assert raised.value.code == "async_handler_in_sync_call"
    finally:
        workflow.close()
        persistence.close()


def test_trace_methods_use_rust_defaults_when_arguments_are_omitted():
    logger = PersistenceStore()
    try:
        before = time.time()
        logger.start_trace(trace_id="default-trace")
        started = {trace["trace_id"]: trace for trace in logger.list_traces()}["default-trace"]
        assert started["agent_name"] == "agent"
        assert started["input_prompt"] == ""
        assert before - 0.001 <= started["start_time"] <= time.time() + 1

        logger.finish_trace(trace_id="default-trace")
        finished = {trace["trace_id"]: trace for trace in logger.list_traces()}["default-trace"]
        assert finished["status"] == "completed"
        assert finished["end_time"] >= finished["start_time"]
        assert abs(finished["end_time"] - time.time()) < 2

        logger.start_trace(trace_id="explicit-trace", agent_name="worker", input_prompt="prompt", start_time=123.0)
        logger.finish_trace(trace_id="explicit-trace", end_time=456.0, status="failed")
        explicit = {trace["trace_id"]: trace for trace in logger.list_traces()}["explicit-trace"]
        assert (explicit["agent_name"], explicit["input_prompt"], explicit["start_time"]) == ("worker", "prompt", 123.0)
        assert (explicit["status"], explicit["end_time"]) == ("failed", 456.0)
    finally:
        logger.close()


def test_snapshots_and_steps_round_trip_through_rust():
    logger = PersistenceStore()
    try:
        logger.save_snapshot(snapshot_id="snapshot", payload={"pending": True})
        assert logger.get_snapshot("snapshot")["payload"] == {"pending": True}
        assert logger.get_snapshot("missing") is None
        snapshot_id = logger.save_step(workflow_id="workflow", step_name="step", step_key="step-0",
                                       input={"index": 1}, output={"ok": True})
        step = logger.get_step_result("workflow", "step", step_key="step-0")
        assert step["snapshot_id"] == snapshot_id and step["status"] == "completed"
        with pytest.raises(InvalidArgumentError, match="non-finite number"):
            logger.save_snapshot_claimed("snapshot-nan", 0, "claim-token", {"unsupported": float("nan")})
    finally:
        logger.close()


def test_list_workflows_uses_rust_default_limit_and_shape():
    logger = PersistenceStore()
    try:
        for index in range(25):
            logger.save_step(snapshot_id=f"snapshot-{index}", workflow_id=f"workflow-{index}", step_name="step",
                             step_key="step-0", input={"index": index}, output={"ok": True})
        workflows = logger.list_workflows()
        assert len(workflows) == 25
        assert all(set(workflow) == {"workflow_id", "step_count"} for workflow in workflows)
    finally:
        logger.close()


@pytest.mark.parametrize("value", [-1, True, 1.5, "1", 1 << 128])
def test_persistence_store_rejects_invalid_capacity_and_query_limits(value):
    with pytest.raises(IshError, match="capacity must be a non-negative integer in range") as raised:
        PersistenceStore(capacity=value)
    assert raised.value.code == "invalid_argument"

    logger = PersistenceStore(capacity=0)
    try:
        assert logger.get_ring_buffer_stats()["capacity"] == 0
        for list_records in (logger.list_traces, logger.list_workflows):
            assert list_records(limit=0) == []
            with pytest.raises(IshError, match="limit must be a non-negative integer in range"):
                list_records(limit=value)
    finally:
        logger.close()


@pytest.mark.parametrize("path", [None, ":memory:", "sqlite:///:memory:"])
def test_persistence_store_normalizes_memory_paths(path):
    logger = PersistenceStore(path=path)
    try:
        assert logger.wal_mode() == "Memory"
    finally:
        logger.close()


def test_persistence_store_opens_dsn_and_expands_home_directory(tmp_path, monkeypatch):
    monkeypatch.setenv("HOME", str(tmp_path))
    monkeypatch.setenv("USERPROFILE", str(tmp_path))
    path = tmp_path / "nested" / "traces.db"
    logger = PersistenceStore(path="sqlite:~/nested/traces.db")
    try:
        assert logger.wal_mode() == "DiskSync"
        assert path.is_file()
    finally:
        logger.close()


def test_persistence_store_rejects_unsupported_backends(tmp_path):
    expected_error = "Persistence backend 'postgresql' is not implemented; use SQLite or a custom persistence object"
    with pytest.raises(IshError, match="postgresql") as raised:
        PersistenceStore(path="postgresql://user:secret@localhost:5432/agents_db")
    assert str(raised.value) == expected_error and raised.value.code == "not_implemented"
    with pytest.raises(IshError, match="mysql"):
        PersistenceStore(path="mysql://root:secret@localhost:3306/prod_agents")
    with pytest.raises(IshError, match="requires path"):
        PersistenceStore(mode="DiskSync")
    store = PersistenceStore(path=f"sqlite:///{tmp_path / 'my_agents.db'}")
    store.close()
    assert (tmp_path / "my_agents.db").is_file()


def test_commit_latency_telemetry_is_bounded_and_starts_empty():
    logger = PersistenceStore()
    assert logger.get_commit_latency_percentiles() == {"count": 0, "p50": 0.0, "p95": 0.0, "p99": 0.0}

    for sample in range(5000):
        logger.record_commit_latency(elapsed_ms=float(sample))

    stats = logger.get_commit_latency_percentiles()
    assert stats == {"count": 4096, "p50": 2951.0, "p95": 4794.0, "p99": 4958.0}
    assert len(logger.commit_latency_samples()) == 4096
    logger.close()


def test_commit_latency_telemetry_can_be_sampled_while_writers_run():
    logger = PersistenceStore()

    def write_samples():
        for sample in range(5_000):
            logger.record_commit_latency(elapsed_ms=float(sample))

    def read_samples():
        return [logger.get_commit_latency_percentiles() for _ in range(200)]

    with ThreadPoolExecutor(max_workers=2) as pool:
        write_task = pool.submit(write_samples)
        read_task = pool.submit(read_samples)
        write_task.result()
        stats = read_task.result()

    assert len(stats) == 200
    assert all(0 <= item["count"] <= 4096 for item in stats)
    assert logger.get_commit_latency_percentiles()["count"] == 4096
    logger.close()


def test_diagnostic_fifo_is_rust_owned_and_bounded():
    logger = PersistenceStore()
    try:
        with pytest.raises(IshError, match="diagnostic_capacity"):
            logger.set_diagnostic_capacity(diagnostic_capacity=0)
        logger.set_diagnostic_capacity(diagnostic_capacity=2)
        for index in range(3):
            logger.record_diagnostic(operation="write", error_type="OSError", message=f"failure-{index}", timestamp=float(index))
        assert [item["message"] for item in logger.diagnostics()["diagnostics"]] == ["failure-1", "failure-2"]
        logger.clear_diagnostics()
        assert logger.diagnostics()["diagnostics"] == []
    finally:
        logger.close()


@pytest.mark.asyncio
async def test_agent_with_string_persistence_is_refused_by_rust():
    """A string is not a persistence store: the Agent passes it on as a host persistence object, which declares no
    hooks, and Rust's agent.run refuses it (the same rule in every SDK). Open a PersistenceStore or use
    resolve_persistence instead."""
    mock = MockModel([ModelResponse(content="Done", tool_calls=[])])
    agent = Agent(request=AgentRequest(agent_name="mem_agent", model_provider=host_model(mock), host_persistence=":memory:"))
    with pytest.raises(ValueError, match="host_persistence declares no hooks"):
        await agent.run_async("test")
    assert mock.call_history == []
    store = host_of(Agent(request=AgentRequest(agent_name="mem_agent", model_provider=host_model(MockModel([ModelResponse(content="Done", tool_calls=[])])),
                  persistence_handle=PersistenceStore(path=":memory:"))))
    assert (await store.run_async("test")).content == "Done"
    assert len(store.persistence.list_traces()) == 1


def test_wal_modes_and_ring_buffer_capacity(tmp_path):
    """WAL modes and ring buffer capacity enforcement."""
    logger_mem = PersistenceStore(mode="Memory", capacity=10)
    assert logger_mem.wal_mode() == "Memory"
    assert logger_mem.save_intent(_intent("i1", "s1", "k1", "tool_a", '{"x": 1}')) == 1
    intent = logger_mem.get_intent(intent_id="i1")
    assert intent is not None and intent["intent_id"] == "i1"

    logger_tiered = PersistenceStore(path=str(tmp_path / "tiered.db"), mode="Tiered", capacity=2, overflow_policy="Reject")
    s1 = logger_tiered.save_intent(_intent("i1", "s1", "k1", "tool_a"))
    s2 = logger_tiered.save_intent(_intent("i2", "s1", "k2", "tool_a"))
    assert s1 == 1 and s2 == 2

    # 3rd push under Reject MUST raise Buffer overflow error
    with pytest.raises(IshError, match="Buffer overflow"):
        logger_tiered.save_intent(_intent("i3", "s1", "k3", "tool_a"))

    # Flushing commits and frees space
    logger_tiered.flush()
    assert logger_tiered.save_intent(_intent("i3", "s1", "k3", "tool_a")) == 3
    logger_mem.close()
    logger_tiered.close()


@pytest.mark.asyncio
async def test_transactional_side_effect_protocol_and_capabilities(tmp_path):
    """Transactional side effects across StableIdempotency, StatusLookup and Neither."""
    logger = PersistenceStore(path=str(tmp_path / "side_effects.db"), mode="DiskSync")
    exec_count = 0

    def payment_tool(args):
        nonlocal exec_count
        exec_count += 1
        return {"status": "success", "charge_id": "ch_456"}

    request = dict(intent_id="intent_pay_1", step_id="step_1", idempotency_key="tx_idem_999", tool_name="stripe",
                   arguments={"amount": 99}, capability_tier="StableIdempotency", execute_fn=payment_tool)
    result1 = await execute_transactional_side_effect(logger, **request)
    assert exec_count == 1 and result1["charge_id"] == "ch_456"
    # Replay with the same idempotency key does not re-execute.
    result2 = await execute_transactional_side_effect(logger, **request)
    assert exec_count == 1 and result2["charge_id"] == "ch_456"

    # Crash recovery with StatusLookup: committed but interrupted before the result was recorded.
    logger.save_intent(_intent("intent_status_1", "step_2", "xfer_888", "wire", tier="StatusLookup"))
    logger.update_intent_status(intent_id="intent_status_1", status="CommittedIntent")

    async def status_lookup_tool(query):
        return {"status": "confirmed_transfer", "id": "wire_123"} if query["idempotency_key"] == "xfer_888" else None

    def fail_if_executed(args):
        raise AssertionError("Should not execute if status lookup resolves the operation!")

    lookup_res = await execute_transactional_side_effect(
        logger, intent_id="intent_status_1", step_id="step_2", idempotency_key="xfer_888", tool_name="wire",
        arguments={}, capability_tier="StatusLookup", execute_fn=fail_if_executed, status_fn=status_lookup_tool)
    assert lookup_res["status"] == "confirmed_transfer"

    # Crash recovery with Neither -> ManualReconciliationRequired
    logger.save_intent(_intent("intent_neither_1", "step_3", "legacy_999", "legacy_api", tier="Neither"))
    logger.update_intent_status(intent_id="intent_neither_1", status="CommittedIntent")
    with pytest.raises(RuntimeError, match="ManualReconciliationRequired"):
        await execute_transactional_side_effect(
            logger, intent_id="intent_neither_1", step_id="step_3", idempotency_key="legacy_999",
            tool_name="legacy_api", arguments={}, capability_tier="Neither", execute_fn=fail_if_executed)
    assert logger.get_intent(intent_id="intent_neither_1")["status"] == "ManualReconciliationRequired"
    logger.close()


@pytest.mark.asyncio
async def test_transactional_side_effect_callbacks_require_finite_json_values():
    logger = PersistenceStore()
    with pytest.raises(IshError, match="not JSON serializable"):
        await execute_transactional_side_effect(
            logger, intent_id="intent_non_json_result", step_id="step_1", idempotency_key="key_non_json_result",
            tool_name="example", arguments={}, capability_tier="StableIdempotency", execute_fn=lambda _args: object())
    with pytest.raises(IshError, match="side-effect callback returned invalid JSON"):
        await execute_transactional_side_effect(
            logger, intent_id="intent_non_finite_result", step_id="step_1", idempotency_key="key_non_finite_result",
            tool_name="example", arguments={}, capability_tier="StableIdempotency", execute_fn=lambda _args: float("nan"))
    logger.close()


@pytest.mark.asyncio
async def test_transactional_side_effect_async_callbacks_use_callers_event_loop():
    logger = PersistenceStore()
    caller_loop = asyncio.get_running_loop()
    lock = asyncio.Lock()
    callback_loops = []

    async def execute(_args):
        callback_loops.append(asyncio.get_running_loop())
        async with lock:
            return {"completed": True}

    result = await execute_transactional_side_effect(
        logger, intent_id="intent_async_callback", step_id="step_async_callback",
        idempotency_key="key_async_callback", tool_name="async-example", arguments={},
        capability_tier="StableIdempotency", execute_fn=execute)
    assert result == {"completed": True}
    assert callback_loops == [caller_loop]
    logger.close()
