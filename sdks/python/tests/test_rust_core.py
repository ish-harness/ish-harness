import json
import os
import warnings
import asyncio
import threading
from concurrent.futures import ThreadPoolExecutor
from types import SimpleNamespace
import pytest
import ish
from ish import (
    HAS_RUST_CORE,
    NativeObjectTable,
    NativeBlobTable,
    NativeEventBus,
    NativeSqliteWalLogger,
    NativeRunner,
    NativeMemoryStore,
    NativeAgentsMdMemory,
    NativeSkillCatalog,
    NativeSandbox,
    NativeBm25Index,
    NativeLwwScratchpad,
    NativePermissionsManager,
    NativeSecretMasker,
    NativeCycleDetector,
    NativeGuardrailChecker,
    NativeAcpSessionManager,
    NativePlan,
)


def test_rust_core_available():
    assert HAS_RUST_CORE is True


def test_runner_execution_options_are_validated_by_rust():
    validate = ish._ish_core.validate_runner_execution_options_py
    validate(None, None)
    validate(0, 0.25)
    with pytest.raises(ValueError, match="worker_id must be an integer or None"):
        validate(True, None)
    with pytest.raises(ValueError, match="worker_id must be an integer or None"):
        validate(1.5, None)
    with pytest.raises(ValueError, match="timeout must be a positive finite number"):
        validate(None, 0)
    with pytest.raises(ValueError, match="timeout must be a positive finite number"):
        validate(None, float("nan"))


def test_rust_native_object_table():
    table = NativeObjectTable()
    assert table.is_empty()
    payload = b"state data in rust blackboard"
    ref = table.store(payload)
    assert ref.startswith("$DATA:")
    assert table.get_str(ref) == "state data in rust blackboard"
    assert table.len() == 1
    assert not table.is_empty()


def test_plan_steps_use_shared_rust_normalization():
    from ish import Plan

    plan = Plan()
    plan.update_steps(
        [
            {
                "step": "inspect",
                "description": "Inspect repository",
                "status": "in_progress",
                "details": "Read code",
            },
            {"task": "Verify behavior", "status": "invalid"},
        ]
    )
    assert [step.model_dump() for step in plan.steps] == [
        {
            "id": "inspect",
            "title": "Inspect repository",
            "status": "in_progress",
            "notes": "Read code",
        },
        {"id": "2", "title": "Verify behavior", "status": "pending", "notes": None},
    ]


def test_rust_native_event_bus():
    bus = NativeEventBus()
    subscribers = bus.publish("telemetry.turn.completed", '{"turn": 1}')
    assert isinstance(subscribers, int)


def test_rust_native_a2a_log_bounds_retention_and_history_clones():
    default_log = ish._ish_core.NativeA2AMessageLog()
    assert default_log.max_messages() == ish._ish_core.A2A_MESSAGE_LOG_DEFAULT_CAPACITY
    assert default_log.max_bytes() == ish._ish_core.A2A_MESSAGE_LOG_DEFAULT_MAX_BYTES

    log = ish._ish_core.NativeA2AMessageLog(max_messages=2, max_bytes=256)
    for number in range(1, 4):
        assert log.try_append_json(
            json.dumps({"number": number, "correlation_id": "run"})
        )

    history = json.loads(log.history_json("run"))
    assert [message["number"] for message in history] == [2, 3]
    assert [
        message["number"] for message in json.loads(log.history_json("run", 1))
    ] == [3]
    assert log.retained_bytes() <= 256
    assert not log.try_append_json(json.dumps({"payload": "x" * 512}))
    assert [message["number"] for message in json.loads(log.history_json("run"))] == [
        2,
        3,
    ]

    log.clear()
    assert log.retained_bytes() == 0
    assert json.loads(log.history_json()) == []


def test_rust_native_metrics_accumulates_errors_and_duration():
    metrics = ish._ish_core.NativeMetrics()
    metrics.record_call("tool", 12.5)
    metrics.record_call("model")
    metrics.record_error()
    metrics.record_error()

    snapshot = json.loads(metrics.snapshot_json())
    assert snapshot["calls"] == {"tool": 1, "model": 1}
    assert snapshot["errors"] == 2
    assert snapshot["total_duration_ms"] == pytest.approx(12.5)
    assert snapshot["total_duration_ms"] >= 0


def test_rust_native_wal_logger(tmp_path):
    db_file = str(tmp_path / "traces.db")
    logger = NativeSqliteWalLogger(db_file)
    logger.start_trace("tr_rust_wal", "engineer_bot", "Write unit test", 0.0)
    logger.finish_trace("tr_rust_wal", 0.05, "SUCCESS")
    assert os.path.exists(db_file)


def test_rust_native_runner_execution():
    class LocalMockModel:
        def __init__(self):
            self.turn = 0

        def _generate_sync(self, history, tools=None, on_chunk=None, **_kwargs):
            self.turn += 1
            if self.turn == 1:
                tc = type(
                    "TC",
                    (),
                    {"id": "c1", "name": "ping", "arguments": {"msg": "hello"}},
                )()
                return type(
                    "R",
                    (),
                    {
                        "content": "Calling ping",
                        "tool_calls": [tc],
                        "prompt_tokens": 10,
                        "completion_tokens": 5,
                    },
                )()
            return type(
                "R",
                (),
                {
                    "content": "Ping acknowledged.",
                    "tool_calls": [],
                    "prompt_tokens": 12,
                    "completion_tokens": 6,
                },
            )()

    class LocalMockTool:
        def __init__(self, name, fn):
            self.name = name
            self.description = "A ping tool"
            self.fn = fn

        def __call__(self, *args, **kwargs):
            return self.fn(*args, **kwargs)

    def ping(msg: str) -> str:
        return f"pong: {msg}"

    runner = NativeRunner(
        model=LocalMockModel(),
        tools=[LocalMockTool("ping", ping)],
        max_turns=5,
        artifact_barrier=False,
    )

    res = runner.run_sync(
        trace_id="tr_runner_test",
        system_prompt="Assistant prompt",
        user_prompt="Run ping",
    )

    assert res.get("content") == "Ping acknowledged."
    assert res.get("tool_calls_count") == 1
    assert res.get("duration_ms") > 0.0


def test_native_runner_types_malformed_tool_arguments_without_changing_message():
    class MalformedArgumentsModel:
        def _generate_sync(self, history, tools=None, on_chunk=None, **_kwargs):
            return SimpleNamespace(
                content=None,
                tool_calls=[
                    SimpleNamespace(
                        id="bad-arguments",
                        name="known_tool",
                        arguments=["not", "an", "object"],
                    )
                ],
                prompt_tokens=1,
                completion_tokens=1,
            )

    class Tool:
        name = "known_tool"
        description = "Must not be called for malformed arguments."

        def __call__(self, **kwargs):
            raise AssertionError("malformed arguments must be rejected before callback")

    runner = NativeRunner(
        model=MalformedArgumentsModel(),
        tools=[Tool()],
        max_turns=2,
        artifact_barrier=False,
    )

    with pytest.raises(
        RuntimeError,
        match="ToolArgumentsError: arguments for 'known_tool' must be a JSON object",
    ):
        runner.run_sync("typed_bad_tool_arguments", "", "call the tool")


def test_native_runner_keeps_unknown_tool_as_model_visible_observation():
    class UnknownToolModel:
        def __init__(self):
            self.calls = 0
            self.follow_up_history = None

        def _generate_sync(self, history, tools=None, on_chunk=None, **_kwargs):
            self.calls += 1
            if self.calls == 1:
                return SimpleNamespace(
                    content=None,
                    tool_calls=[
                        SimpleNamespace(
                            id="unknown-tool-call",
                            name="not_registered",
                            arguments={},
                        )
                    ],
                    prompt_tokens=1,
                    completion_tokens=1,
                )
            self.follow_up_history = history
            return SimpleNamespace(
                content="Recovered after the tool error.",
                tool_calls=[],
                prompt_tokens=1,
                completion_tokens=1,
            )

    model = UnknownToolModel()
    runner = NativeRunner(
        model=model,
        tools=[],
        max_turns=2,
        artifact_barrier=False,
    )
    result = runner.run_sync("unknown_tool_observation", "", "try a missing tool")

    assert result["content"] == "Recovered after the tool error."
    assert model.calls == 2
    assert any(
        message.get("role") == "tool"
        and message.get("content") == "Tool 'not_registered' not found"
        for message in model.follow_up_history
    )


def test_native_runner_keeps_python_exceptions_fatal_and_tool_returns_recoverable():
    class OneToolModel:
        def __init__(self, tool_name, verify_tool_result=False):
            self.turn = 0
            self.tool_name = tool_name
            self.verify_tool_result = verify_tool_result

        def _generate_sync(self, history, tools=None, on_chunk=None, **_kwargs):
            self.turn += 1
            if self.turn == 1:
                return SimpleNamespace(
                    content=None,
                    tool_calls=[
                        SimpleNamespace(
                            id="typed-error-call",
                            name=self.tool_name,
                            arguments={},
                        )
                    ],
                    prompt_tokens=1,
                    completion_tokens=1,
                )

            if self.verify_tool_result:
                assert any(
                    message.role == "tool"
                    and "recoverable tool return" in (message.content or "")
                    for message in history
                )
            return SimpleNamespace(
                content="completed",
                tool_calls=[],
                prompt_tokens=1,
                completion_tokens=1,
            )

    class FatalPythonTool:
        name = "fatal_python_tool"
        description = "Raises a Python exception."

        def __call__(self):
            raise ValueError("original callback exception")

    fatal_runner = NativeRunner(
        model=OneToolModel("fatal_python_tool"),
        tools=[FatalPythonTool()],
        max_turns=3,
        artifact_barrier=False,
    )
    with pytest.raises(ValueError, match="original callback exception"):
        fatal_runner.run_sync("tr_typed_tool_error_fatal", "", "run the failing tool")

    class ReturningTool:
        name = "returning_tool"
        description = "Returns a normal tool result."

        def __call__(self):
            return "recoverable tool return"

    recoverable_runner = NativeRunner(
        model=OneToolModel("returning_tool", verify_tool_result=True),
        tools=[ReturningTool()],
        max_turns=3,
        artifact_barrier=False,
    )
    result = recoverable_runner.run_sync(
        "tr_typed_tool_error_recoverable", "", "run the returning tool"
    )
    assert result["content"] == "completed"


def test_native_runner_return_direct_skips_follow_up_model_call():
    class LocalMockModel:
        def __init__(self):
            self.calls = 0

        def _generate_sync(self, history, tools=None, on_chunk=None, **_kwargs):
            self.calls += 1
            tc = type(
                "TC",
                (),
                {"id": "direct-1", "name": "lookup", "arguments": {"key": "answer"}},
            )()
            return type(
                "R",
                (),
                {
                    "content": None,
                    "tool_calls": [tc],
                    "prompt_tokens": 10,
                    "completion_tokens": 5,
                },
            )()

    class LocalMockTool:
        name = "lookup"
        description = "Return a value."
        return_direct = True

        def __call__(self, **kwargs):
            return f"value: {kwargs['key']}"

    model = LocalMockModel()
    runner = NativeRunner(
        model=model, tools=[LocalMockTool()], max_turns=5, artifact_barrier=False
    )
    result = runner.run_sync(
        trace_id="tr_direct_tool_test", system_prompt="", user_prompt="Look up answer"
    )

    assert result.get("content") == "value: answer"
    assert result.get("tool_calls_count") == 1
    assert model.calls == 1


@pytest.mark.asyncio
async def test_native_runner_async_tool_uses_captured_loop_and_rejects_direct_blocking():
    caller_loop = asyncio.get_running_loop()

    class LocalMockModel:
        def __init__(self):
            self.turn = 0

        def _generate_sync(self, history, tools=None, on_chunk=None, **_kwargs):
            self.turn += 1
            if self.turn == 1:
                call = SimpleNamespace(
                    id="async-call-1",
                    name="loop_bound",
                    arguments={"value": "safe"},
                )
                return SimpleNamespace(
                    content=None,
                    tool_calls=[call],
                    prompt_tokens=1,
                    completion_tokens=1,
                )
            return SimpleNamespace(
                content="done",
                tool_calls=[],
                prompt_tokens=1,
                completion_tokens=1,
            )

    tool_loops = []

    class LoopBoundTool:
        name = "loop_bound"
        description = "Uses an asyncio resource from the caller loop."

        async def __call__(self, value: str) -> str:
            assert asyncio.get_running_loop() is caller_loop
            tool_loops.append(asyncio.get_running_loop())
            await asyncio.sleep(0)
            return value

    runner = NativeRunner(
        model=LocalMockModel(),
        tools=[LoopBoundTool()],
        max_turns=3,
        artifact_barrier=False,
    )

    with pytest.raises(RuntimeError, match="asyncio.to_thread"):
        runner.run_sync("tr_loop_guard", "", "go")

    result = await asyncio.to_thread(runner.run_sync, "tr_loop_safe", "", "go")
    assert result.get("content") == "done"
    assert tool_loops == [caller_loop]


@pytest.mark.asyncio
async def test_native_runner_async_model_uses_captured_loop():
    caller_loop = asyncio.get_running_loop()
    observed_loops = []

    class AsyncModel:
        async def generate(self, history, **kwargs):
            observed_loops.append(asyncio.get_running_loop())
            await asyncio.sleep(0)
            return SimpleNamespace(
                content="model complete",
                tool_calls=[],
                prompt_tokens=2,
                completion_tokens=1,
            )

    runner = NativeRunner(
        model=AsyncModel(),
        tools=[],
        max_turns=2,
        artifact_barrier=False,
    )
    result = await asyncio.to_thread(runner.run_sync, "tr_async_model_loop", "", "go")
    assert result.get("content") == "model complete"
    assert observed_loops == [caller_loop]


def test_native_runner_async_tool_rejects_a_stopped_captured_loop():
    class LocalMockModel:
        def __init__(self):
            self.turn = 0

        def _generate_sync(self, history, tools=None, on_chunk=None, **_kwargs):
            self.turn += 1
            if self.turn == 1:
                call = SimpleNamespace(
                    id="stopped-loop-call",
                    name="loop_bound",
                    arguments={},
                )
                return SimpleNamespace(
                    content=None,
                    tool_calls=[call],
                    prompt_tokens=1,
                    completion_tokens=1,
                )
            return SimpleNamespace(
                content="done",
                tool_calls=[],
                prompt_tokens=1,
                completion_tokens=1,
            )

    class LoopBoundTool:
        name = "loop_bound"
        description = "Uses an async callback."
        called = False

        async def __call__(self) -> str:
            type(self).called = True
            return "done"

    async def build_runner():
        return NativeRunner(
            model=LocalMockModel(),
            tools=[LoopBoundTool()],
            max_turns=3,
            artifact_barrier=False,
        )

    runner = asyncio.run(build_runner())
    result = runner.run_sync("tr_stopped_loop", "", "go")
    assert result.get("tool_calls_count") == 1
    assert LoopBoundTool.called is False
    tool_error = next(
        message["content"]
        for message in result["history"]
        if message.get("role") == "tool"
    )
    assert "loop has stopped" in tool_error


def test_native_runner_async_callback_exits_if_captured_loop_stops_mid_call():
    loop = asyncio.new_event_loop()

    def serve_loop():
        loop.run_forever()
        # Run once more to process the cancellation queued by the native
        # bridge after detecting the stop, then exit on the scheduled stop.
        loop.run_forever()

    loop_thread = threading.Thread(target=serve_loop, daemon=True)
    loop_thread.start()
    tool_started = threading.Event()

    class Model:
        def __init__(self):
            self.calls = 0

        def _generate_sync(self, history, tools=None, on_chunk=None, **_kwargs):
            self.calls += 1
            if self.calls == 1:
                call = SimpleNamespace(id="mid-stop", name="wait", arguments={})
                return SimpleNamespace(
                    content=None,
                    tool_calls=[call],
                    prompt_tokens=1,
                    completion_tokens=1,
                )
            return SimpleNamespace(
                content="done", tool_calls=[], prompt_tokens=1, completion_tokens=1
            )

    class Tool:
        name = "wait"
        description = "Wait forever on the owner event loop."

        async def __call__(self):
            tool_started.set()
            await asyncio.Event().wait()

    async def build_runner():
        return NativeRunner(
            model=Model(), tools=[Tool()], max_turns=2, artifact_barrier=False
        )

    runner = asyncio.run_coroutine_threadsafe(build_runner(), loop).result(timeout=2)
    try:
        with ThreadPoolExecutor(max_workers=1) as pool:
            result_future = pool.submit(runner.run_sync, "tr_mid_stop", "", "go")
            assert tool_started.wait(timeout=2)
            loop.call_soon_threadsafe(loop.call_later, 0.05, loop.stop)
            loop.call_soon_threadsafe(loop.stop)
            result = result_future.result(timeout=3)
        tool_error = next(
            message["content"]
            for message in result["history"]
            if message.get("role") == "tool"
        )
        assert "stopped before the callback completed" in tool_error
    finally:
        if loop.is_running():
            loop.call_soon_threadsafe(loop.stop)
        loop_thread.join(timeout=2)
        pending = asyncio.all_tasks(loop)
        for task in pending:
            task.cancel()
        if pending:
            loop.run_until_complete(asyncio.gather(*pending, return_exceptions=True))
        loop.close()


def test_all_native_rust_core_primitives_exposed(tmp_path):
    """Verify all ported Rust modules are exposed and functional via _ish_core / ish."""
    # NativeBlobTable
    bt = NativeBlobTable(str(tmp_path / "blobs"))
    assert bt.is_empty()
    h = bt.store(b"binary_payload")
    assert h.startswith("$BLOB:")
    assert bt.get(h) == b"binary_payload"
    assert not bt.is_empty()

    # NativeMemoryStore & NativeAgentsMdMemory
    ms = NativeMemoryStore()
    ms.store("tenant_1", "k1", "val1")
    assert ms.get("k1", "tenant_1") == "val1"
    md = NativeAgentsMdMemory(str(tmp_path / "AGENTS.md"))
    md.append_pitfall("Avoid blocking calls", "async")
    assert "Avoid blocking calls" in md.load()

    # NativeSkillCatalog
    sc = NativeSkillCatalog()
    sc.register("s1", "Desc 1", "Body 1")
    assert sc.get("s1") == "Body 1"

    # NativeSandbox
    sb = NativeSandbox(str(tmp_path))
    sb.write_file("a.txt", "hello world\n")
    assert "hello world" in sb.read_file("a.txt", 1, 10)

    # NativeBm25Index & NativeLwwScratchpad
    bm = NativeBm25Index(1.5, 0.75)
    bm.add_document("rust core performance engine")
    assert len(bm.search("rust", 1)) == 1
    lww = NativeLwwScratchpad("node_1")
    lww.set("k", '"v"', 10.0)
    assert lww.get("k") == '"v"'

    # NativePermissionsManager, NativeSecretMasker, NativeCycleDetector, NativeGuardrailChecker
    pm = NativePermissionsManager([(["src/**"], ["read"], "allow")], "deny")
    assert pm.check("read", "src/lib.rs") is True
    explanation = json.loads(pm.explain("read", "src/lib.rs"))
    assert explanation["allowed"] is True
    assert explanation["source"] == "rule"
    assert explanation["matched_rule_index"] == 0
    sm = NativeSecretMasker(["secret_abc_123"])
    assert "[SECRET:" in sm.mask("token: secret_abc_123")
    cd = NativeCycleDetector(2, 5)
    assert cd.record_and_check("t", "{}") == (False, 1)
    assert cd.record_and_check("t", "{}") == (True, 2)
    gc = NativeGuardrailChecker(["rm -rf"], ["drop table"])
    assert gc.check("rm -rf /") is not None

    # NativeAcpSessionManager & NativePlan
    acp = NativeAcpSessionManager()
    needs_agent, resp, _, _ = acp.handle_rpc(
        '{"jsonrpc":"2.0","id":1,"method":"initialize"}'
    )
    assert needs_agent is False and "ish-acp" in resp
    plan = NativePlan()
    plan.update_steps([("1", "Build", "completed", None)])
    assert "[COMPLETED]" in plan.to_markdown()


def test_native_guardrail_stage_api_preserves_first_violation_details():
    from ish import _ish_core

    checkers = [
        _ish_core.NativeGuardrailChecker([], ["blocked-keyword"]),
        _ish_core.NativeGuardrailChecker(["rm -rf"], []),
    ]
    payload = "blocked-keyword and rm -rf"

    assert _ish_core.check_guardrails_py(checkers, "tool_output", payload) == (
        "tool_output",
        "ValueError",
        "Content Policy Violation: Keyword 'blocked-keyword' is not permitted.",
    )
    with pytest.raises(ValueError, match="unsupported tool guardrail stage"):
        _ish_core.check_guardrails_py(checkers, "input", payload)


def test_legacy_python_submodules_removed():
    """Verify legacy Python submodules ported to Rust have been removed."""
    import importlib

    for mod_name in [
        "ish.context.search",
        "ish.primitives.planning",
        "ish.integrations.protocols.acp",
        "ish.integrations.protocols.a2a",
        "ish.integrations.protocols.agui",
    ]:
        with pytest.raises(ModuleNotFoundError):
            importlib.import_module(mod_name)


def test_crypto_backend_dispatch_and_parity():
    """Verify runtime SHA-256 backend detection, observability, and parity with OpenSSL (Phase 1)."""
    import hashlib
    from ish import _ish_core

    payload = b"High-throughput vector SHA-256 validation test string for Apple Silicon ARMv8 crypto."
    expected_digest = hashlib.sha256(payload).hexdigest()

    info = _ish_core.get_crypto_backend_info_py(len(payload))
    assert info["hash_algorithm"] == "SHA-256"
    assert any(
        feature in info["cpu_features"] for feature in ("neon", "sha-ni", "avx2")
    )

    # 1. Hardware accelerated
    digest_acc, info_acc = _ish_core.hash_sha256_py(payload)
    assert digest_acc == expected_digest
    assert info_acc["backend"] in (
        "apple-commoncrypto",
        "aarch64-crypto",
        "software-scalar",
    )

    # 2. Software scalar fallback
    digest_scalar, info_scalar = _ish_core.hash_sha256_py(
        payload, forced_backend="software-scalar"
    )
    assert digest_scalar == expected_digest
    assert info_scalar["backend"] == "software-scalar"

    # 3. Forced aarch64-crypto
    digest_crate, info_crate = _ish_core.hash_sha256_py(
        payload, forced_backend="aarch64-crypto"
    )
    assert digest_crate == expected_digest
    assert info_crate["backend"] in ("aarch64-crypto", "sha2-fallback")

    # 4. Apple CommonCrypto on macOS
    import sys

    if sys.platform == "darwin":
        digest_apple, info_apple = _ish_core.hash_sha256_py(
            payload, forced_backend="apple-commoncrypto"
        )
        assert digest_apple == expected_digest
        assert info_apple["backend"] == "apple-commoncrypto"


def test_python_eventbus_polling_and_batching():
    """Verify Rust-backed EventBus subscription polling and batch FFI."""
    from ish import EventBus

    bus = EventBus(topic_grammar="fnmatch")
    subscription = bus.subscribe("incident.*")
    bus.publish_sync("incident.p0", "fire_alarm")
    assert bus.poll(subscription)["messages"] == ['"fire_alarm"']

    # Batched FFI delivery
    batch = [
        ("incident.p1", "db_down"),
        ("incident.p2", "slow_query"),
        ("routine.sync", "heartbeat"),
    ]
    delivered = bus.publish_batch(batch)
    assert len(delivered) == 3

    # MQTT grammar
    mqtt_bus = EventBus(topic_grammar="mqtt")
    single = mqtt_bus.subscribe("sensor.+")
    multi = mqtt_bus.subscribe("sensor.#")
    mqtt_bus.publish_sync("sensor.cpu", "90%")
    assert mqtt_bus.poll(single)["messages"] == ['"90%"']
    assert mqtt_bus.poll(multi)["messages"] == ['"90%"']
    mqtt_bus.publish_sync("sensor.server.cpu", "95%")
    assert mqtt_bus.poll(single)["messages"] == []
    assert mqtt_bus.poll(multi)["messages"] == ['"95%"']


def test_eventbus_unset_defaults_are_resolved_by_rust():
    from ish import EventBus

    bus = EventBus()
    assert bus.topic_grammar == "fnmatch"
    subscription = bus.subscribe()
    event = bus.publish_sync("defaults.check", "payload")
    assert event.source == "system"
    polled = bus.poll(subscription)
    assert polled["messages"] == ['"payload"']


def test_channel_event_requires_timestamp_from_shared_event_record():
    from ish.events import ChannelEvent

    with pytest.raises(TypeError, match="timestamp"):
        ChannelEvent(event_id="e1", topic="t", source="s", payload=None)

    event = ChannelEvent(
        event_id="e1", topic="t", source="s", payload=None, timestamp=1.25
    )
    assert event.timestamp == 1.25


def test_phase5_bounded_backpressure_and_delivery_gaps():
    from ish.events import BoundedMailbox, MessageClass

    # 1. Byte and count bounded mailbox
    # max_messages=3, max_bytes=100, max_msg_bytes=30
    mailbox = BoundedMailbox(
        max_messages=3, max_bytes=100, max_msg_bytes=30, overflow_policy="DropOldest"
    )

    # Payload exceeding max_msg_bytes fails immediately
    with pytest.raises(RuntimeError, match="exceeds limit"):
        mailbox.send("test", "x" * 35, MessageClass.ORDINARY_NOTIFICATIONS)

    # 2. BestEffortTelemetry: drops oldest and records delivery gap
    s1 = mailbox.send("telemetry", "m1", MessageClass.BEST_EFFORT_TELEMETRY)
    s2 = mailbox.send("telemetry", "m2", MessageClass.BEST_EFFORT_TELEMETRY)
    s3 = mailbox.send("telemetry", "m3", MessageClass.BEST_EFFORT_TELEMETRY)
    assert len(mailbox) == 3

    # 4th message drops s1
    s4 = mailbox.send("telemetry", "m4", MessageClass.BEST_EFFORT_TELEMETRY)
    assert len(mailbox) == 3
    assert s4 == 4

    gaps = mailbox.drain_delivery_gaps()
    assert len(gaps) == 1
    assert gaps[0]["first_missing_sequence"] == s1
    assert gaps[0]["last_missing_sequence"] == s1
    assert gaps[0]["gap_count"] == 1

    # 3. OrdinaryNotifications: Rejects on overflow
    mb_reject = BoundedMailbox(
        max_messages=2, max_bytes=100, max_msg_bytes=50, overflow_policy="Reject"
    )
    mb_reject.send("notif", "n1", MessageClass.ORDINARY_NOTIFICATIONS)
    mb_reject.send("notif", "n2", MessageClass.ORDINARY_NOTIFICATIONS)
    with pytest.raises(RuntimeError, match="Queue capacity reached"):
        mb_reject.send("notif", "n3", MessageClass.ORDINARY_NOTIFICATIONS)

    # 4. WorkflowStateTransitions: Fails closed, never drops silently
    mb_wf = BoundedMailbox(
        max_messages=1, max_bytes=100, max_msg_bytes=50, overflow_policy="DropOldest"
    )
    mb_wf.send("wf", "step1", MessageClass.WORKFLOW_STATE_TRANSITIONS)
    with pytest.raises(RuntimeError, match="Workflow state transition rejected"):
        mb_wf.send("wf", "step2", MessageClass.WORKFLOW_STATE_TRANSITIONS)

    # 5. Low-cardinality telemetry tags
    tags = mailbox.static_telemetry_tags(MessageClass.BEST_EFFORT_TELEMETRY, "gap")
    assert tags["event_class"] == "telemetry"
    assert tags["status"] == "gap"
    for k, v in tags.items():
        assert "secret" not in v and "tenant" not in v and "session" not in v


def test_memory_mailbox_encodes_json_payloads_consistently():
    from ish.events import BoundedMailbox

    mailbox = BoundedMailbox()
    assert mailbox.is_empty()
    mailbox.send("events.data", {"z": 1, "a": [True, "café"]})
    assert not mailbox.is_empty()
    first = mailbox.pop()
    assert first["payload"] == '{"a":[true,"café"],"z":1}'
    assert first["class"] == "BestEffortTelemetry"
    assert mailbox.is_empty()
    mailbox.send("events.data", "verbatim\nstring")
    assert mailbox.pop()["payload"] == "verbatim\nstring"
    with pytest.raises(ValueError, match="finite JSON values"):
        mailbox.send("events.data", {"value": float("nan")})
    with pytest.raises(ValueError, match="finite JSON values"):
        mailbox.send("events.data", b"not json")


def test_memory_mailbox_rejects_durable_class_without_silent_acceptance():
    from ish.events import BoundedMailbox, MessageClass

    mailbox = BoundedMailbox()
    with pytest.raises(RuntimeError, match="requires a persistent mailbox backend"):
        mailbox.send("inbox.agent", "message", MessageClass.DURABLE_MAILBOX_MESSAGES)

    assert len(mailbox) == 0
    assert mailbox.pop() is None
    # A rejected durable send does not consume a visible queue sequence.
    assert (
        mailbox.send("inbox.agent", "message", MessageClass.ORDINARY_NOTIFICATIONS) == 1
    )


def test_mailbox_tenant_backlog_quota_matches_shared_rust_default_and_override(
    tmp_path,
):
    from ish.events import BoundedMailbox, DurableMailbox

    bounded_default = BoundedMailbox(max_bytes=128)
    assert bounded_default.max_tenant_backlog_bytes == 50 * 1024 * 1024
    assert bounded_default._native.max_tenant_backlog_bytes == 50 * 1024 * 1024

    bounded_override = BoundedMailbox(max_tenant_backlog_bytes=4096)
    assert bounded_override._native.max_tenant_backlog_bytes == 4096

    durable = DurableMailbox(
        str(tmp_path / "tenant-quota-mailbox.sqlite"), max_tenant_backlog_bytes=8192
    )
    assert durable._native.max_tenant_backlog_bytes == 8192


def test_mailboxes_share_tenant_backlog_quota_only_for_matching_tenant_ids(tmp_path):
    from ish.events import BoundedMailbox, DurableMailbox

    first = BoundedMailbox(max_tenant_backlog_bytes=5, tenant_id="python-quota-tenant")
    second = BoundedMailbox(max_tenant_backlog_bytes=5, tenant_id="python-quota-tenant")
    isolated = BoundedMailbox(max_tenant_backlog_bytes=5)
    first.send("a", "123")
    with pytest.raises(RuntimeError, match="Tenant backlog"):
        second.send("b", "456")
    isolated.send("c", "456")
    assert first.pop()["payload"] == "123"
    second.send("b", "456")

    first_path = str(tmp_path / "first.sqlite")
    second_path = str(tmp_path / "second.sqlite")
    durable_first = DurableMailbox(
        first_path, max_tenant_backlog_bytes=5, tenant_id="python-durable-tenant"
    )
    durable_second = DurableMailbox(
        second_path, max_tenant_backlog_bytes=5, tenant_id="python-durable-tenant"
    )
    durable_first.send("a", "123")
    with pytest.raises(RuntimeError, match="Tenant backlog"):
        durable_second.send("b", "456")
    assert durable_first.pop()["payload"] == "123"
    durable_second.send("b", "456")


def test_sqlite_durable_mailbox_survives_reopen_and_preserves_sequences(tmp_path):
    from ish.events import DurableMailbox

    path = str(tmp_path / "mailbox.sqlite")
    mailbox = DurableMailbox(path, max_messages=4, max_bytes=64, max_msg_bytes=32)
    assert mailbox.send("inbox.agent", "one") == 1
    assert mailbox.send("inbox.agent", {"value": 2}) == 2
    del mailbox

    reopened = DurableMailbox(path, max_messages=4, max_bytes=64, max_msg_bytes=32)
    assert len(reopened) == 2
    assert not reopened.is_empty()
    assert reopened.current_bytes == len("one") + len('{"value":2}')
    assert reopened.pop()["payload"] == "one"
    assert reopened.send("inbox.agent", "three") == 3
    assert reopened.pop()["payload"] == '{"value":2}'
    assert reopened.pop()["payload"] == "three"
    assert reopened.pop() is None
    assert reopened.is_empty()


def test_sqlite_durable_mailbox_uses_canonical_json_and_rejects_non_json(tmp_path):
    from ish.events import DurableMailbox

    mailbox = DurableMailbox(str(tmp_path / "canonical-mailbox.sqlite"))
    mailbox.send("inbox.agent", {"z": 1, "a": [True, "café"]})
    assert mailbox.pop()["payload"] == '{"a":[true,"café"],"z":1}'
    mailbox.send("inbox.agent", "verbatim\nstring")
    assert mailbox.pop()["payload"] == "verbatim\nstring"

    with pytest.raises(ValueError, match="finite JSON values"):
        mailbox.send("inbox.agent", {"value": object()})
    with pytest.raises(ValueError, match="finite JSON values"):
        mailbox.send("inbox.agent", {"value": float("nan")})
    with pytest.raises(ValueError, match="finite JSON values"):
        mailbox.send("inbox.agent", b"not json")


def test_sqlite_durable_mailbox_claim_requires_ack_and_recovers_expired_lease(tmp_path):
    import time

    from ish.events import DurableMailbox

    path = str(tmp_path / "claimed-mailbox.sqlite")
    mailbox = DurableMailbox(path)
    mailbox.send("inbox.agent", {"job": 1})
    first = mailbox.claim(lease_seconds=0.02)
    assert first["message"]["payload"] == '{"job":1}'
    assert mailbox.claim() is None
    assert len(mailbox) == 1

    time.sleep(0.04)
    second = mailbox.claim()
    assert second["message"]["seq"] == first["message"]["seq"]
    assert second["lease_token"] != first["lease_token"]
    assert not mailbox.ack(first["message"]["seq"], first["lease_token"])
    assert mailbox.ack(second["message"]["seq"], second["lease_token"])
    assert len(mailbox) == 0
