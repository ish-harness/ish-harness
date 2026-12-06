from mock_model import MockModel
import asyncio
import json
import pytest
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from types import SimpleNamespace
from ish import (
    Agent,
    ModelResponse,
    SQLiteLogger,
    DurableWorkflow,
    ConnectorPersistence,
    resolve_persistence,
)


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


@pytest.mark.asyncio
async def test_connector_persistence_uses_rust_wal_operations():
    connector = _MemoryConnector()
    persistence = ConnectorPersistence(connector, wal_mode="Memory")
    try:
        await persistence.start_trace("connector-trace", "agent", "hello", 1.0)
        assert ("traces", "connector-trace") in connector.rows
        await persistence.save_session_message("session", "user", "hello")
        assert len(await persistence.get_session_history("session")) == 1
    finally:
        await persistence.close()


@pytest.mark.asyncio
async def test_spans_property_batches_rust_storage_for_sqlite_and_connector(tmp_path):
    async def populate(persistence):
        await persistence.start_trace("trace-b", agent_name="agent")
        await persistence.start_trace("trace-a", agent_name="agent")
        await persistence.start_trace("trace-empty", agent_name="agent")
        await persistence.log_span(
            SimpleNamespace(
                span_id="span-b-1",
                trace_id="trace-b",
                parent_span_id=None,
                entity_name="tool",
                entity_type="tool",
                output_payload=None,
                duration_ms=1.0,
            )
        )
        await persistence.log_span(
            SimpleNamespace(
                span_id="span-a-1",
                trace_id="trace-a",
                parent_span_id="span-b-1",
                entity_name="model",
                entity_type="model",
                output_payload={"answer": 42},
                duration_ms=2.0,
            )
        )

    sqlite = SQLiteLogger(db_path=str(tmp_path / "batch-spans.db"))
    connector_impl = _MemoryConnector()
    connector = ConnectorPersistence(connector_impl, wal_mode="Memory")
    try:
        await populate(sqlite)
        await populate(connector)

        sqlite_spans = sqlite.spans
        connector_impl.query_calls.clear()
        connector_spans = connector.spans

        assert sqlite_spans == connector_spans
        assert list(connector_spans) == ["trace-b", "trace-a", "trace-empty"]
        assert connector_impl.query_calls == ["traces", "spans"]
        assert connector_spans["trace-a"][0]["parent_span_id"] == "span-b-1"
        assert connector_spans["trace-b"][0]["status"] == "completed"
        assert connector_spans["trace-empty"] == []
    finally:
        await sqlite.close()
        await connector.close()


@pytest.mark.asyncio
async def test_async_storage_connector_powers_agent_and_durable_workflow():
    class AsyncConnector(_MemoryConnector):
        async def get(self, collection, key):
            await asyncio.sleep(0)
            return super().get(collection, key)

        async def put(self, collection, key, record):
            await asyncio.sleep(0)
            super().put(collection, key, record)

        async def put_if(self, collection, key, record, expected_revision):
            await asyncio.sleep(0)
            return super().put_if(collection, key, record, expected_revision)

        async def query(self, collection, filters, order_by, descending, limit):
            await asyncio.sleep(0)
            return super().query(collection, filters, order_by, descending, limit)

        async def delete(self, collection, key):
            await asyncio.sleep(0)
            return super().delete(collection, key)

    connector = AsyncConnector()
    persistence = ConnectorPersistence(connector, wal_mode="Memory")
    agent = Agent(model=MockModel([ModelResponse(content="connected")]), persistence=persistence)
    workflow = DurableWorkflow(workflow_id="async-connector-workflow", entry="step", persistence=persistence)
    workflow.add_step("step", lambda state: {"result": state["value"]}).add_edge("step", "END")
    try:
        result = await agent.run("exercise async connector")
        assert result.content == "connected"
        workflow_result = await workflow.run({"value": 42})
        assert workflow_result["state"]["result"] == 42
        assert connector.rows
        with pytest.raises(RuntimeError, match="cannot be called synchronously on the running asyncio event-loop thread"):
            persistence._native.list_traces(10)
    finally:
        await workflow.close()
        agent.close()
        await persistence.close()


@pytest.mark.asyncio
async def test_trace_methods_use_rust_defaults_when_arguments_are_omitted():
    logger = SQLiteLogger()
    try:
        before = time.time()
        await logger.start_trace("default-trace")
        started = {trace["trace_id"]: trace for trace in await logger.list_traces()}[
            "default-trace"
        ]
        assert started["agent_name"] == "agent"
        assert started["input_prompt"] == ""
        assert before - 0.001 <= started["start_time"] <= time.time() + 1

        await logger.finish_trace("default-trace")
        finished = {trace["trace_id"]: trace for trace in await logger.list_traces()}[
            "default-trace"
        ]
        assert finished["status"] == "completed"
        assert finished["end_time"] >= finished["start_time"]

        await logger.start_trace("explicit-trace", "worker", "prompt", 123.0)
        await logger.finish_trace("explicit-trace", 456.0, "failed")
        explicit = {trace["trace_id"]: trace for trace in await logger.list_traces()}[
            "explicit-trace"
        ]
        assert (
            explicit["agent_name"],
            explicit["input_prompt"],
            explicit["start_time"],
        ) == ("worker", "prompt", 123.0)
        assert (explicit["status"], explicit["end_time"]) == ("failed", 456.0)
    finally:
        await logger.close()


@pytest.mark.asyncio
async def test_end_trace_uses_epoch_seconds_like_start_trace():
    logger = SQLiteLogger()
    try:
        await logger.start_trace("end-trace-clock")
        await logger.end_trace("end-trace-clock")
        trace = next(
            item
            for item in await logger.list_traces()
            if item["trace_id"] == "end-trace-clock"
        )
        assert trace["end_time"] >= trace["start_time"]
        assert abs(trace["end_time"] - time.time()) < 2
        assert trace["status"] == "completed"
    finally:
        await logger.close()


@pytest.mark.asyncio
async def test_end_trace_does_not_infer_status_from_error_text():
    logger = SQLiteLogger()
    try:
        await logger.start_trace("explicit-status")
        await logger.end_trace("explicit-status", error="failure text")
        trace = next(
            item
            for item in await logger.list_traces()
            if item["trace_id"] == "explicit-status"
        )
        assert trace["status"] == "completed"

        await logger.start_trace("explicit-failed-status")
        await logger.end_trace(
            "explicit-failed-status", error="failure text", status="failed"
        )
        trace = next(
            item
            for item in await logger.list_traces()
            if item["trace_id"] == "explicit-failed-status"
        )
        assert trace["status"] == "failed"
    finally:
        await logger.close()


@pytest.mark.asyncio
async def test_persistence_json_helpers_reject_non_json_values():
    logger = SQLiteLogger()
    try:
        with pytest.raises(TypeError, match="snapshot_data must be a dictionary"):
            await logger.save_snapshot(
                "snapshot-type", snapshot_data=["not", "an", "object"]
            )
        with pytest.raises(
            ValueError, match="Snapshot payload must contain finite JSON"
        ):
            await logger.save_snapshot(
                "snapshot-object", snapshot_data={"unsupported": object()}
            )
        with pytest.raises(
            ValueError, match="Snapshot payload must contain finite JSON"
        ):
            await logger.save_snapshot_claimed(
                "snapshot-nan", 0, "claim-token", unsupported=float("nan")
            )

        span = SimpleNamespace(
            trace_id="trace-json",
            span_id="span-json",
            entity_type="model",
            entity_name="generate",
            output_payload={"unsupported": object()},
            duration_ms=0,
        )
        with pytest.raises(ValueError, match="Span output must contain finite JSON"):
            await logger.log_span(span)
        assert logger.diagnostics == ()

        with pytest.raises(
            ValueError, match="Workflow claim output must contain finite JSON"
        ):
            await logger.reconcile_workflow_execution_claim(
                "workflow-json",
                "step",
                "step-0",
                "completed",
                output={"unsupported": object()},
            )
    finally:
        await logger.close()


@pytest.mark.asyncio
async def test_list_workflows_uses_rust_default_limit_and_shape():
    logger = SQLiteLogger()
    try:
        for index in range(25):
            await logger.save_step_result(
                snapshot_id=f"snapshot-{index}",
                workflow_id=f"workflow-{index}",
                step_name="step",
                step_key="step-0",
                input_payload={"index": index},
                output_payload={"ok": True},
            )
        workflows = await logger.list_workflows()
        assert len(workflows) == 25
        assert all(
            set(workflow) == {"workflow_id", "step_count"} for workflow in workflows
        )
    finally:
        await logger.close()


@pytest.mark.parametrize("value", [-1, True, 1.5, "1", 1 << 128])
async def test_sqlite_logger_rejects_invalid_capacity_and_query_limits(value):
    with pytest.raises(ValueError, match="capacity must be a non-negative integer in range"):
        SQLiteLogger(capacity=value)

    logger = SQLiteLogger(capacity=0)
    try:
        assert logger.ring_buffer_stats()[-1] == 0
        for list_records in (logger.list_traces, logger.list_workflows):
            assert await list_records(0) == []
            with pytest.raises(ValueError, match="limit must be a non-negative integer in range"):
                list_records(value)
    finally:
        await logger.close()


@pytest.mark.parametrize("path", [None, ":memory:", "sqlite:///:memory:"])
async def test_sqlite_logger_normalizes_memory_paths(path):
    logger = SQLiteLogger(db_path=path)
    try:
        assert logger.wal_mode == "Memory"
        assert logger.db_path is None
    finally:
        await logger.close()


async def test_sqlite_logger_opens_dsn_and_expands_home_directory(tmp_path, monkeypatch):
    monkeypatch.setenv("HOME", str(tmp_path))
    monkeypatch.setenv("USERPROFILE", str(tmp_path))
    path = tmp_path / "nested" / "traces.db"
    logger = SQLiteLogger(db_path="sqlite:~/nested/traces.db")
    try:
        assert logger.wal_mode == "DiskSync"
        assert isinstance(logger.db_path, str)
        assert Path(logger.db_path) == path
        assert path.is_file()
    finally:
        await logger.close()


def test_sqlite_logger_rejects_an_unsupported_dsn():
    with pytest.raises(NotImplementedError, match="postgresql"):
        SQLiteLogger(db_path="postgresql://localhost/db")


def test_resolve_persistence(tmp_path):
    """Verify resolve_persistence handles diverse database connection schemes."""
    # 1. Default SQLite
    p_default = resolve_persistence(None)
    assert isinstance(p_default, SQLiteLogger)

    # 2. In-Memory
    p_mem = resolve_persistence(":memory:")
    assert isinstance(p_mem, SQLiteLogger)

    p_dsn_mem = resolve_persistence("sqlite:///:memory:")
    assert isinstance(p_dsn_mem, SQLiteLogger)

    # 3. SQLite URI (isolated to temp dir so it doesn't pollute the repository root)
    db_file = str(tmp_path / "my_agents.db")
    p_sql = resolve_persistence(f"sqlite:///{db_file}")
    assert isinstance(p_sql, SQLiteLogger)
    assert p_sql.db_path == db_file

    # External SQL DSNs must not silently become an in-memory SQLite logger.
    expected_error = (
        "Persistence backend 'postgresql' is not implemented; "
        "use SQLite or a custom persistence object"
    )
    with pytest.raises(NotImplementedError, match="postgresql") as resolved_error:
        resolve_persistence("postgresql://user:secret@localhost:5432/agents_db")
    assert str(resolved_error.value) == expected_error
    with pytest.raises(NotImplementedError, match="postgresql") as direct_error:
        SQLiteLogger(db_path="postgresql://user:secret@localhost:5432/agents_db")
    assert str(direct_error.value) == expected_error
    with pytest.raises(NotImplementedError, match="mysql"):
        resolve_persistence("mysql://root:secret@localhost:3306/prod_agents")


def test_commit_latency_telemetry_is_bounded_and_starts_empty():
    logger = SQLiteLogger()
    assert logger.get_commit_latency_percentiles() == {
        "count": 0.0,
        "p50": 0.0,
        "p95": 0.0,
        "p99": 0.0,
    }

    for sample in range(5000):
        logger._record_commit_latency(float(sample))

    stats = logger.get_commit_latency_percentiles()
    assert stats["count"] == 4096.0
    assert stats["p50"] == 2951.0
    assert stats["p95"] == 4794.0
    assert stats["p99"] == 4958.0


def test_commit_latency_telemetry_can_be_sampled_while_writers_run():
    logger = SQLiteLogger()

    def write_samples():
        for sample in range(20_000):
            logger._record_commit_latency(float(sample))

    def read_samples():
        return [logger.get_commit_latency_percentiles() for _ in range(500)]

    with ThreadPoolExecutor(max_workers=2) as pool:
        write_task = pool.submit(write_samples)
        read_task = pool.submit(read_samples)
        write_task.result()
        stats = read_task.result()

    assert len(stats) == 500
    assert all(0 <= item["count"] <= 4096 for item in stats)
    assert logger.get_commit_latency_percentiles()["count"] == 4096


@pytest.mark.asyncio
async def test_agent_with_string_persistence():
    """Verify Agent accepts a connection string directly."""
    mock = MockModel([ModelResponse(content="Done", tool_calls=[])])
    agent = Agent(
        name="mem_agent",
        model=mock,
        persistence=":memory:",
    )
    assert isinstance(agent.persistence, SQLiteLogger)
    res = await agent.run("test")
    assert res.content == "Done"
    assert len(agent.persistence.traces) == 1


@pytest.mark.asyncio
async def test_wal_modes_and_ring_buffer_capacity(tmp_path):
    """Test WAL modes and ring buffer capacity enforcement."""
    # 1. Memory WAL mode (< 0.05 ms)
    logger_mem = SQLiteLogger(wal_mode="Memory", capacity=10)
    assert logger_mem.wal_mode == "Memory"
    seq = await logger_mem.persist_intent(
        "i1", "s1", "k1", "tool_a", '{"x": 1}', "StableIdempotency"
    )
    assert seq == 1
    intent = await logger_mem.get_intent("i1")
    assert intent is not None
    assert intent["intent_id"] == "i1"

    # 2. Tiered WAL mode with non-overwriting buffer capacity
    db_file = str(tmp_path / "tiered.db")
    logger_tiered = SQLiteLogger(
        db_path=db_file, wal_mode="Tiered", capacity=2, overflow_policy="Reject"
    )
    s1 = await logger_tiered.persist_intent(
        "i1", "s1", "k1", "tool_a", "{}", "StableIdempotency"
    )
    s2 = await logger_tiered.persist_intent(
        "i2", "s1", "k2", "tool_a", "{}", "StableIdempotency"
    )
    assert s1 == 1 and s2 == 2

    # 3rd push under Reject MUST raise Buffer overflow error
    with pytest.raises(RuntimeError, match="Buffer overflow"):
        await logger_tiered.persist_intent(
            "i3", "s1", "k3", "tool_a", "{}", "StableIdempotency"
        )

    # Flushing commits and frees space
    await logger_tiered.flush()
    s3 = await logger_tiered.persist_intent(
        "i3", "s1", "k3", "tool_a", "{}", "StableIdempotency"
    )
    assert s3 == 3


def test_sqlite_logger_uses_rust_path_and_mode_defaults():
    logger = SQLiteLogger()
    try:
        assert logger.wal_mode == "Memory"
    finally:
        import asyncio

        asyncio.run(logger.close())

    sentinel = SQLiteLogger(db_path=":memory:")
    try:
        assert sentinel.wal_mode == "Memory"
    finally:
        import asyncio

        asyncio.run(sentinel.close())

    with pytest.raises(RuntimeError, match="requires path"):
        SQLiteLogger(wal_mode="DiskSync")


@pytest.mark.asyncio
async def test_transactional_side_effect_protocol_and_capabilities(tmp_path):
    """Test Transactional Side-Effect Protocol across StableIdempotency, StatusLookup, and Neither."""
    db_file = str(tmp_path / "side_effects.db")
    logger = SQLiteLogger(db_path=db_file, wal_mode="DiskSync")

    # 1. Normal execution with StableIdempotency
    exec_count = 0

    def payment_tool(args):
        nonlocal exec_count
        exec_count += 1
        return {"status": "success", "charge_id": "ch_456"}

    result1 = await logger.execute_transactional_side_effect(
        intent_id="intent_pay_1",
        step_id="step_1",
        idempotency_key="tx_idem_999",
        tool_name="stripe",
        arguments={"amount": 99},
        capability_tier="StableIdempotency",
        execute_fn=payment_tool,
    )
    assert exec_count == 1
    assert result1["charge_id"] == "ch_456"

    # Replay with same idempotency key does not re-execute!
    result2 = await logger.execute_transactional_side_effect(
        intent_id="intent_pay_1",
        step_id="step_1",
        idempotency_key="tx_idem_999",
        tool_name="stripe",
        arguments={"amount": 99},
        capability_tier="StableIdempotency",
        execute_fn=payment_tool,
    )
    assert exec_count == 1
    assert result2["charge_id"] == "ch_456"

    # 2. Crash recovery with StatusLookup
    # Simulate an intent that was committed but interrupted before result was recorded
    await logger.persist_intent(
        "intent_status_1", "step_2", "xfer_888", "wire", "{}", "StatusLookup"
    )
    await logger.update_intent_status("intent_status_1", "CommittedIntent")

    async def status_lookup_tool(key):
        if key == "xfer_888":
            return {"status": "confirmed_transfer", "id": "wire_123"}
        return None

    def fail_if_executed(args):
        raise AssertionError(
            "Should not execute if status lookup resolves the operation!"
        )

    lookup_res = await logger.execute_transactional_side_effect(
        intent_id="intent_status_1",
        step_id="step_2",
        idempotency_key="xfer_888",
        tool_name="wire",
        arguments={},
        capability_tier="StatusLookup",
        execute_fn=fail_if_executed,
        status_fn=status_lookup_tool,
    )
    assert lookup_res["status"] == "confirmed_transfer"

    # 3. Crash recovery with Neither -> Transitions to ManualReconciliationRequired
    await logger.persist_intent(
        "intent_neither_1", "step_3", "legacy_999", "legacy_api", "{}", "Neither"
    )
    await logger.update_intent_status("intent_neither_1", "CommittedIntent")

    with pytest.raises(RuntimeError, match="ManualReconciliationRequired"):
        await logger.execute_transactional_side_effect(
            intent_id="intent_neither_1",
            step_id="step_3",
            idempotency_key="legacy_999",
            tool_name="legacy_api",
            arguments={},
            capability_tier="Neither",
            execute_fn=fail_if_executed,
        )

    saved_intent = await logger.get_intent("intent_neither_1")
    assert saved_intent["status"] == "ManualReconciliationRequired"


@pytest.mark.asyncio
async def test_transactional_side_effect_callbacks_require_finite_json_values():
    logger = SQLiteLogger()

    with pytest.raises(RuntimeError, match="not JSON serializable"):
        await logger.execute_transactional_side_effect(
            intent_id="intent_non_json_result",
            step_id="step_1",
            idempotency_key="key_non_json_result",
            tool_name="example",
            arguments={},
            capability_tier="StableIdempotency",
            execute_fn=lambda _args: object(),
        )
    with pytest.raises(RuntimeError, match="Out of range float values"):
        await logger.execute_transactional_side_effect(
            intent_id="intent_non_finite_result",
            step_id="step_1",
            idempotency_key="key_non_finite_result",
            tool_name="example",
            arguments={},
            capability_tier="StableIdempotency",
            execute_fn=lambda _args: float("nan"),
        )


@pytest.mark.asyncio
async def test_transactional_side_effect_async_callbacks_use_callers_event_loop():
    logger = SQLiteLogger()
    caller_loop = asyncio.get_running_loop()
    lock = asyncio.Lock()
    callback_loops = []

    async def execute(_args):
        callback_loops.append(asyncio.get_running_loop())
        async with lock:
            return {"completed": True}

    result = await logger.execute_transactional_side_effect(
        intent_id="intent_async_callback",
        step_id="step_async_callback",
        idempotency_key="key_async_callback",
        tool_name="async-example",
        arguments={},
        capability_tier="StableIdempotency",
        execute_fn=execute,
    )
    assert result == {"completed": True}
    assert callback_loops == [caller_loop]

    async def sync_api_callback(_args):
        return {"should_not_run": True}

    with pytest.raises(RuntimeError, match="require the async API"):
        logger.execute_transactional_side_effect_sync(
            intent_id="intent_sync_async_callback",
            step_id="step_sync_async_callback",
            idempotency_key="key_sync_async_callback",
            tool_name="async-example",
            arguments={},
            capability_tier="StableIdempotency",
            execute_fn=sync_api_callback,
        )


@pytest.mark.asyncio
async def test_sqlite_logger_exposes_bounded_failure_diagnostics_without_swallowing():
    logger = SQLiteLogger(diagnostic_capacity=2)

    class FailingNative:
        def __init__(self):
            self._diagnostics = []

        def log_span(self, *_args):
            raise OSError("span disk failure")

        def flush(self):
            raise OSError("flush disk failure")

        def close(self):
            self.flush()

        def record_diagnostic(self, operation, error_type, message, timestamp):
            self._diagnostics.append({
                "operation": operation,
                "error_type": error_type,
                "message": message[:1000],
                "timestamp": timestamp,
            })
            self._diagnostics = self._diagnostics[-2:]

        def diagnostics_json(self):
            return json.dumps(self._diagnostics)

        def clear_diagnostics(self):
            self._diagnostics.clear()

    logger._native = FailingNative()
    span = SimpleNamespace(
        trace_id="trace",
        span_id="span",
        entity_type="model",
        entity_name="generate",
        output_payload=None,
        duration_ms=0,
    )
    for _ in range(3):
        with pytest.raises(OSError, match="span disk failure"):
            await logger.log_span(span)
    with pytest.raises(OSError, match="flush disk failure"):
        await logger.close()

    diagnostics = logger.diagnostics
    assert len(diagnostics) == 2
    assert [item["operation"] for item in diagnostics] == ["log_span", "close.flush"]
    assert diagnostics[0]["error_type"] == "OSError"
    assert diagnostics[0]["message"] == "span disk failure"
    assert diagnostics[1]["message"] == "flush disk failure"

    # Returned records are snapshots, not aliases to internal diagnostic state.
    diagnostics[0]["message"] = "changed"
    assert logger.diagnostics[0]["message"] == "span disk failure"
    logger.clear_diagnostics()
    assert logger.diagnostics == ()


@pytest.mark.asyncio
async def test_sqlite_logger_records_trace_failure_before_propagating():
    logger = SQLiteLogger()

    class FailingNative:
        def __init__(self):
            self._diagnostics = []

        def start_trace(self, *_args):
            raise RuntimeError("trace unavailable")

        def finish_trace(self, *_args):
            raise RuntimeError("finish unavailable")

        def record_diagnostic(self, operation, error_type, message, timestamp):
            self._diagnostics.append({
                "operation": operation,
                "error_type": error_type,
                "message": message[:1000],
                "timestamp": timestamp,
            })

        def diagnostics_json(self):
            return json.dumps(self._diagnostics)

    logger._native = FailingNative()
    with pytest.raises(RuntimeError, match="trace unavailable"):
        await logger.start_trace("trace", "agent", "prompt", 1.0)
    with pytest.raises(RuntimeError, match="finish unavailable"):
        await logger.end_trace("trace", end_time=2.0)

    assert [item["operation"] for item in logger.diagnostics] == [
        "start_trace",
        "end_trace",
    ]
    assert [item["message"] for item in logger.diagnostics] == [
        "trace unavailable",
        "finish unavailable",
    ]


def test_sqlite_logger_rejects_nonpositive_diagnostic_capacity():
    with pytest.raises(ValueError, match="diagnostic_capacity"):
        SQLiteLogger(diagnostic_capacity=0)


def test_sqlite_logger_diagnostic_fifo_is_rust_owned_and_bounded():
    logger = SQLiteLogger(diagnostic_capacity=2)
    try:
        for index in range(3):
            logger._native.record_diagnostic("write", "OSError", f"failure-{index}", index)
        assert [item["message"] for item in logger.diagnostics] == ["failure-1", "failure-2"]
        logger.clear_diagnostics()
        assert logger.diagnostics == ()
    finally:
        import asyncio

        asyncio.run(logger.close())
