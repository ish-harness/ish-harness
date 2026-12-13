from mock_model import host_model
import json
import os
import warnings
import asyncio
import threading
from concurrent.futures import ThreadPoolExecutor
from types import SimpleNamespace
import pytest
from ish.errors import InvalidArgumentError, IshError
from ish._ish_core import NativeMemoryStore, NativePermissionsManager, NativeRunner, NativeSandbox, NativeSkillCatalog, NativeSqliteWalLogger
from ish import AgentsMdMemory, BlobTable, BM25Index, CycleDetector, EventBus, GuardrailChecker, ObjectTable, Plan, Scratchpad, SecretMasker
import ish
from ish import (
    HAS_RUST_CORE,
)


def test_rust_core_available():
    assert HAS_RUST_CORE is True


def test_runner_execution_options_are_validated_by_rust():
    validate = ish._ish_core.validate_runner_execution_options_py
    validate(None, None)
    validate(0, 0.25)
    with pytest.raises(IshError, match="worker_id must be an integer or None"):
        validate(True, None)
    with pytest.raises(IshError, match="worker_id must be an integer or None"):
        validate(1.5, None)
    with pytest.raises(IshError, match="timeout must be a positive finite number"):
        validate(None, 0)
    with pytest.raises(
        InvalidArgumentError,
        match=r"payload contains a non-finite number \(NaN or Infinity\)",
    ):
        validate(None, float("nan"))


def test_rust_native_object_table():
    table = ObjectTable()
    assert table.len() == 0
    payload = b"state data in rust blackboard"
    ref = table.store(bytes=list(payload))
    assert ref.startswith("$DATA:")
    assert table.get_string(ref) == "state data in rust blackboard"
    assert table.len() == 1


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
    assert plan.steps() == [
        {
            "id": "inspect",
            "title": "Inspect repository",
            "status": "in_progress",
            "notes": "Read code",
        },
        {"id": "2", "title": "Verify behavior", "status": "pending", "notes": None},
    ]


def test_rust_native_event_bus():
    bus = EventBus()
    event = bus.publish("telemetry.turn.completed", payload={"turn": 1})
    assert event["topic"] == "telemetry.turn.completed"
    assert event["payload"] == '{"turn":1}'


def test_rust_native_metrics_accumulates_errors_and_duration():
    metrics = ish.MetricsInterceptor()
    metrics.record_call(entity_type="tool", duration_ms=12.5)
    metrics.record_call(entity_type="model")
    metrics.record_error()
    metrics.record_error()

    snapshot = metrics.snapshot()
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

        def generate(self, history, tools=None, chunks=None, **_kwargs):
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
        model=host_model(LocalMockModel()),
        tools=[LocalMockTool("ping", ping)],
        max_turns=5,
        artifact_barrier=False,
    )

    res = runner.run_sync({"trace_id": "tr_runner_test", "system_prompt": "Assistant prompt", "user_prompt": "Run ping"})

    assert res.get("content") == "Ping acknowledged."
    assert res.get("tool_calls_count") == 1
    assert res.get("duration_ms") > 0.0


def test_native_runner_types_malformed_tool_arguments_without_changing_message():
    class MalformedArgumentsModel:
        def generate(self, history, tools=None, chunks=None, **_kwargs):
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
        model=host_model(MalformedArgumentsModel()),
        tools=[Tool()],
        max_turns=2,
        artifact_barrier=False,
    )

    with pytest.raises(
        RuntimeError,
        match="ToolArgumentsError: arguments for 'known_tool' must be a JSON object",
    ):
        runner.run_sync({"trace_id": "typed_bad_tool_arguments", "system_prompt": "", "user_prompt": "call the tool"})


def test_native_runner_keeps_unknown_tool_as_model_visible_observation():
    class UnknownToolModel:
        def __init__(self):
            self.calls = 0
            self.follow_up_history = None

        def generate(self, history, tools=None, chunks=None, **_kwargs):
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
        model=host_model(model),
        tools=[],
        max_turns=2,
        artifact_barrier=False,
    )
    result = runner.run_sync({"trace_id": "unknown_tool_observation", "system_prompt": "", "user_prompt": "try a missing tool"})

    assert result["content"] == "Recovered after the tool error."
    assert model.calls == 2
    assert any(
        message.get("role") == "tool"
        and message.get("content") == "Tool 'not_registered' not found"
        for message in model.follow_up_history
    )


def test_native_runner_reports_python_tool_exceptions_and_tool_returns_to_the_model():
    class OneToolModel:
        def __init__(self, tool_name, verify_tool_result=False):
            self.turn = 0
            self.tool_name = tool_name
            self.verify_tool_result = verify_tool_result

        def generate(self, history, tools=None, chunks=None, **_kwargs):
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
                    and self.verify_tool_result in (message.content or "")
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

    failing_model = OneToolModel(
        "fatal_python_tool",
        verify_tool_result="Error executing tool 'fatal_python_tool': original callback exception",
    )
    failing_runner = NativeRunner(
        model=host_model(failing_model),
        tools=[FatalPythonTool()],
        max_turns=3,
        artifact_barrier=False,
    )
    # A host tool exception is reported to the model (default report mode); the run continues.
    result = failing_runner.run_sync({"trace_id": "tr_typed_tool_error_fatal", "system_prompt": "", "user_prompt": "run the failing tool"})
    assert result["content"] == "completed"
    assert failing_model.turn == 2

    class ReturningTool:
        name = "returning_tool"
        description = "Returns a normal tool result."

        def __call__(self):
            return "recoverable tool return"

    recoverable_runner = NativeRunner(
        model=host_model(OneToolModel("returning_tool", verify_tool_result="recoverable tool return")),
        tools=[ReturningTool()],
        max_turns=3,
        artifact_barrier=False,
    )
    result = recoverable_runner.run_sync(
        {"trace_id": "tr_typed_tool_error_recoverable", "system_prompt": "", "user_prompt": "run the returning tool"}
    )
    assert result["content"] == "completed"


def test_native_runner_return_direct_skips_follow_up_model_call():
    class LocalMockModel:
        def __init__(self):
            self.calls = 0

        def generate(self, history, tools=None, chunks=None, **_kwargs):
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
        model=host_model(model), tools=[LocalMockTool()], max_turns=5, artifact_barrier=False
    )
    result = runner.run_sync({"trace_id": "tr_direct_tool_test", "system_prompt": "", "user_prompt": "Look up answer"})

    assert result.get("content") == "value: answer"
    assert result.get("tool_calls_count") == 1
    assert model.calls == 1


@pytest.mark.asyncio
async def test_native_runner_async_tool_uses_captured_loop_and_rejects_direct_blocking():
    caller_loop = asyncio.get_running_loop()

    class LocalMockModel:
        def __init__(self):
            self.turn = 0

        def generate(self, history, tools=None, chunks=None, **_kwargs):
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
        model=host_model(LocalMockModel()),
        tools=[LoopBoundTool()],
        max_turns=3,
        artifact_barrier=False,
    )

    from ish.errors import BlockingCallInAsyncContextError

    with pytest.raises(BlockingCallInAsyncContextError, match="use the asynchronous form of the call"):
        runner.run_sync({"trace_id": "tr_loop_guard", "system_prompt": "", "user_prompt": "go"})

    result = await asyncio.to_thread(runner.run_sync, {"trace_id": "tr_loop_safe", "system_prompt": "", "user_prompt": "go"})
    assert result.get("content") == "done"
    assert tool_loops == [caller_loop]


@pytest.mark.asyncio
async def test_native_runner_async_model_uses_captured_loop():
    caller_loop = asyncio.get_running_loop()
    observed_loops = []

    class AsyncModel:
        async def generate_async(self, history, tools=None, chunks=None, **kwargs):
            observed_loops.append(asyncio.get_running_loop())
            await asyncio.sleep(0)
            return SimpleNamespace(
                content="model complete",
                tool_calls=[],
                prompt_tokens=2,
                completion_tokens=1,
            )

    runner = NativeRunner(
        model=host_model(AsyncModel()),
        tools=[],
        max_turns=2,
        artifact_barrier=False,
    )
    result = await asyncio.to_thread(runner.run_sync, {"trace_id": "tr_async_model_loop", "system_prompt": "", "user_prompt": "go"})
    assert result.get("content") == "model complete"
    assert observed_loops == [caller_loop]


def test_native_runner_async_tool_rejects_a_stopped_captured_loop():
    class LocalMockModel:
        def __init__(self):
            self.turn = 0

        def generate(self, history, tools=None, chunks=None, **_kwargs):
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
            model=host_model(LocalMockModel()),
            tools=[LoopBoundTool()],
            max_turns=3,
            artifact_barrier=False,
        )

    runner = asyncio.run(build_runner())
    result = runner.run_sync({"trace_id": "tr_stopped_loop", "system_prompt": "", "user_prompt": "go"})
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

        def generate(self, history, tools=None, chunks=None, **_kwargs):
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
            model=host_model(Model()), tools=[Tool()], max_turns=2, artifact_barrier=False
        )

    runner = asyncio.run_coroutine_threadsafe(build_runner(), loop).result(timeout=2)
    try:
        with ThreadPoolExecutor(max_workers=1) as pool:
            result_future = pool.submit(runner.run_sync, {"trace_id": "tr_mid_stop", "system_prompt": "", "user_prompt": "go"})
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
    # BlobTable
    bt = BlobTable(directory=str(tmp_path / "blobs"))
    assert bt.is_empty()
    h = bt.store(bytes=list(b"binary_payload"))["reference"]
    assert h.startswith("$BLOB:")
    assert bytes(bt.get(h)["bytes"]) == b"binary_payload"
    assert not bt.is_empty()

    # NativeMemoryStore & AgentsMdMemory
    ms = NativeMemoryStore()
    ms.store("tenant_1", "k1", "val1")
    assert ms.get("k1", "tenant_1") == "val1"
    md = AgentsMdMemory(path=str(tmp_path / "AGENTS.md"))
    md.append_pitfall(pitfall="Avoid blocking calls", context="async")
    assert "Avoid blocking calls" in md.load()

    # NativeSkillCatalog
    sc = NativeSkillCatalog()
    sc.register("s1", "Desc 1", "Body 1")
    assert sc.get("s1") == "Body 1"

    # NativeSandbox
    sb = NativeSandbox(str(tmp_path))
    sb.write_file("a.txt", "hello world\n")
    assert "hello world" in sb.read_file("a.txt", 1, 10)

    # BM25Index & Scratchpad
    bm = BM25Index(k1=1.5, b=0.75)
    bm.add_document("rust core performance engine")
    assert len(bm.search("rust", top_k=1)) == 1
    lww = Scratchpad(node_id="node_1")
    lww.set("k", "v", timestamp=10.0)
    assert lww.get("k") == "v"

    # NativePermissionsManager, SecretMasker, CycleDetector, GuardrailChecker
    pm = NativePermissionsManager([(["src/**"], ["read"], "allow")], "deny")
    assert pm.check("read", "src/lib.rs") is True
    explanation = json.loads(pm.explain("read", "src/lib.rs"))
    assert explanation["allowed"] is True
    assert explanation["source"] == "rule"
    assert explanation["matched_rule_index"] == 0
    sm = SecretMasker(known_secrets=["secret_abc_123"])
    assert "[SECRET:" in sm.mask(text="token: secret_abc_123")
    cd = CycleDetector(max_repeated_calls=2, window_size=5)
    assert cd.record("t", payload_hash="{}") == {"cycle": False, "repeated_calls": 1}
    assert cd.record("t", payload_hash="{}") == {"cycle": True, "repeated_calls": 2}
    gc = GuardrailChecker(denied_commands=["rm -rf"], blocked_keywords=["drop table"])
    assert gc.check("rm -rf /") is not None

    # Plan
    plan = Plan()
    plan.update_steps([{"id": "1", "title": "Build", "status": "completed"}])
    assert "[COMPLETED]" in plan.to_markdown()


def test_native_guardrail_stage_api_preserves_first_violation_details():
    from ish._kernel import IshError

    checkers = [
        GuardrailChecker(blocked_keywords=["blocked-keyword"]),
        GuardrailChecker(denied_commands=["rm -rf"]),
    ]
    handles = [checker.handle for checker in checkers]
    payload = "blocked-keyword and rm -rf"

    assert checkers[0].check_all(handles, "tool_output", payload) == {
        "stage": "tool_output",
        "violation_type": "ValueError",
        "message": "Content Policy Violation: Keyword 'blocked-keyword' is not permitted.",
    }
    with pytest.raises(IshError, match="unsupported tool guardrail stage: input"):
        checkers[0].check_all(handles, "input", payload)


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

    bus = EventBus(grammar="fnmatch")
    subscription = bus.subscribe(pattern="incident.*")
    bus.publish("incident.p0", payload="fire_alarm")
    assert bus.poll(subscription)["messages"] == ['"fire_alarm"']

    # Batched FFI delivery
    batch = [
        {"topic": "incident.p1", "payload": "db_down"},
        {"topic": "incident.p2", "payload": "slow_query"},
        {"topic": "routine.sync", "payload": "heartbeat"},
    ]
    delivered = bus.publish_batch(batch)
    assert len(delivered) == 3
    assert bus.poll(subscription)["messages"] == ['"db_down"', '"slow_query"']

    # MQTT grammar
    mqtt_bus = EventBus(grammar="mqtt")
    single = mqtt_bus.subscribe(pattern="sensor.+")
    multi = mqtt_bus.subscribe(pattern="sensor.#")
    mqtt_bus.publish("sensor.cpu", payload="90%")
    assert mqtt_bus.poll(single)["messages"] == ['"90%"']
    assert mqtt_bus.poll(multi)["messages"] == ['"90%"']
    mqtt_bus.publish("sensor.server.cpu", payload="95%")
    assert mqtt_bus.poll(single)["messages"] == []
    assert mqtt_bus.poll(multi)["messages"] == ['"95%"']


def test_eventbus_unset_defaults_are_resolved_by_rust():
    from ish import EventBus

    bus = EventBus()
    assert bus.topic_grammar == "fnmatch"
    subscription = bus.subscribe()
    event = bus.publish("defaults.check", payload="payload")
    assert event["source"] == "system"
    polled = bus.poll(subscription)
    assert polled["messages"] == ['"payload"']


def test_phase5_bounded_backpressure_and_delivery_gaps():
    from ish.events import BoundedMailbox
    from ish.dto import MessageClass

    # 1. Byte and count bounded mailbox
    # max_queue_messages=3, max_queue_bytes=100, max_message_bytes=30
    mailbox = BoundedMailbox(
        max_queue_messages=3, max_queue_bytes=100, max_message_bytes=30, overflow_policy="DropOldest"
    )

    # Payload exceeding max_msg_bytes fails immediately
    with pytest.raises(RuntimeError, match="exceeds limit"):
        mailbox.send("test", payload="x" * 35, message_class=MessageClass.ORDINARY_NOTIFICATIONS)

    # 2. BestEffortTelemetry: drops oldest and records delivery gap
    s1 = mailbox.send("telemetry", payload="m1", message_class=MessageClass.BEST_EFFORT_TELEMETRY)
    s2 = mailbox.send("telemetry", payload="m2", message_class=MessageClass.BEST_EFFORT_TELEMETRY)
    s3 = mailbox.send("telemetry", payload="m3", message_class=MessageClass.BEST_EFFORT_TELEMETRY)
    assert mailbox.stats()["len"] == 3

    # 4th message drops s1
    s4 = mailbox.send("telemetry", payload="m4", message_class=MessageClass.BEST_EFFORT_TELEMETRY)
    assert mailbox.stats()["len"] == 3
    assert s4 == 4

    gaps = mailbox.drain_delivery_gaps()
    assert len(gaps) == 1
    assert gaps[0]["first_missing_sequence"] == s1
    assert gaps[0]["last_missing_sequence"] == s1
    assert gaps[0]["gap_count"] == 1

    # 3. OrdinaryNotifications: Rejects on overflow
    mb_reject = BoundedMailbox(
        max_queue_messages=2, max_queue_bytes=100, max_message_bytes=50, overflow_policy="Reject"
    )
    mb_reject.send("notif", payload="n1", message_class=MessageClass.ORDINARY_NOTIFICATIONS)
    mb_reject.send("notif", payload="n2", message_class=MessageClass.ORDINARY_NOTIFICATIONS)
    with pytest.raises(RuntimeError, match="Queue capacity reached"):
        mb_reject.send("notif", payload="n3", message_class=MessageClass.ORDINARY_NOTIFICATIONS)

    # 4. WorkflowStateTransitions: Fails closed, never drops silently
    mb_wf = BoundedMailbox(
        max_queue_messages=1, max_queue_bytes=100, max_message_bytes=50, overflow_policy="DropOldest"
    )
    mb_wf.send("wf", payload="step1", message_class=MessageClass.WORKFLOW_STATE_TRANSITIONS)
    with pytest.raises(RuntimeError, match="Workflow state transition rejected"):
        mb_wf.send("wf", payload="step2", message_class=MessageClass.WORKFLOW_STATE_TRANSITIONS)

    # 5. Low-cardinality telemetry tags
    tags = mailbox.static_telemetry_tags(MessageClass.BEST_EFFORT_TELEMETRY, "gap")
    assert tags["event_class"] == "telemetry"
    assert tags["status"] == "gap"
    for k, v in tags.items():
        assert "secret" not in v and "tenant" not in v and "session" not in v


def test_memory_mailbox_encodes_json_payloads_consistently():
    from ish.events import BoundedMailbox

    mailbox = BoundedMailbox()
    assert mailbox.stats()["len"] == 0
    mailbox.send("events.data", payload={"z": 1, "a": [True, "café"]})
    assert mailbox.stats()["len"] == 1
    first = mailbox.pop()
    assert first["payload"] == '{"a":[true,"café"],"z":1}'
    assert first["class"] == "BestEffortTelemetry"
    assert mailbox.stats()["len"] == 0
    mailbox.send("events.data", payload="verbatim\nstring")
    assert mailbox.pop()["payload"] == "verbatim\nstring"
    with pytest.raises(InvalidArgumentError, match="non-finite number"):
        mailbox.send("events.data", payload={"value": float("nan")})
    with pytest.raises(TypeError, match="not JSON serializable"):
        mailbox.send("events.data", payload=b"not json")


def test_memory_mailbox_rejects_durable_class_without_silent_acceptance():
    from ish.events import BoundedMailbox
    from ish.dto import MessageClass

    mailbox = BoundedMailbox()
    with pytest.raises(RuntimeError, match="requires a persistent mailbox backend"):
        mailbox.send("inbox.agent", payload="message", message_class=MessageClass.DURABLE_MAILBOX_MESSAGES)

    assert mailbox.stats()["len"] == 0
    assert mailbox.pop() is None
    # A rejected durable send does not consume a visible queue sequence.
    assert (
        mailbox.send("inbox.agent", payload="message", message_class=MessageClass.ORDINARY_NOTIFICATIONS) == 1
    )


def test_mailbox_tenant_backlog_quota_matches_shared_rust_default_and_override(
    tmp_path,
):
    from ish.events import BoundedMailbox, DurableMailbox

    bounded_default = BoundedMailbox(max_queue_bytes=128, tenant_id="python-default-quota")
    assert bounded_default.send("a", payload="x" * 64) == 1

    bounded_override = BoundedMailbox(max_tenant_backlog_bytes=4, tenant_id="python-override-quota")
    with pytest.raises(RuntimeError, match="Tenant backlog"):
        bounded_override.send("a", payload="12345")

    durable = DurableMailbox(
        str(tmp_path / "tenant-quota-mailbox.sqlite"), max_tenant_backlog_bytes=8192
    )
    assert durable.quota()["max_tenant_backlog_bytes"] == 8192


def test_mailboxes_share_tenant_backlog_quota_only_for_matching_tenant_ids(tmp_path):
    from ish.events import BoundedMailbox, DurableMailbox

    first = BoundedMailbox(max_tenant_backlog_bytes=5, tenant_id="python-quota-tenant")
    second = BoundedMailbox(max_tenant_backlog_bytes=5, tenant_id="python-quota-tenant")
    isolated = BoundedMailbox(max_tenant_backlog_bytes=5)
    first.send("a", payload="123")
    with pytest.raises(RuntimeError, match="Tenant backlog"):
        second.send("b", payload="456")
    isolated.send("c", payload="456")
    assert first.pop()["payload"] == "123"
    second.send("b", payload="456")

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
    mailbox = DurableMailbox(path, max_queue_messages=4, max_queue_bytes=64, max_message_bytes=32)
    assert mailbox.send("inbox.agent", payload="one") == 1
    assert mailbox.send("inbox.agent", {"value": 2}) == 2
    mailbox.close()

    reopened = DurableMailbox(path, max_queue_messages=4, max_queue_bytes=64, max_message_bytes=32)
    assert reopened.len() == 2
    assert not reopened.is_empty()
    assert reopened.current_bytes() == len("one") + len('{"value":2}')
    assert reopened.pop()["payload"] == "one"
    assert reopened.send("inbox.agent", "three") == 3
    assert reopened.pop()["payload"] == '{"value":2}'
    assert reopened.pop()["payload"] == "three"
    assert reopened.pop() is None
    assert reopened.is_empty()


def test_sqlite_durable_mailbox_uses_canonical_json_and_rejects_non_json(tmp_path):
    from ish.events import DurableMailbox

    mailbox = DurableMailbox(str(tmp_path / "canonical-mailbox.sqlite"))
    mailbox.send("inbox.agent", payload={"z": 1, "a": [True, "café"]})
    assert mailbox.pop()["payload"] == '{"a":[true,"café"],"z":1}'
    mailbox.send("inbox.agent", payload="verbatim\nstring")
    assert mailbox.pop()["payload"] == "verbatim\nstring"

    with pytest.raises(TypeError, match="not JSON serializable"):
        mailbox.send("inbox.agent", {"value": object()})
    with pytest.raises(InvalidArgumentError, match="non-finite number"):
        mailbox.send("inbox.agent", payload={"value": float("nan")})
    with pytest.raises(TypeError, match="not JSON serializable"):
        mailbox.send("inbox.agent", payload=b"not json")


def test_sqlite_durable_mailbox_claim_requires_ack_and_recovers_expired_lease(tmp_path):
    import time

    from ish.events import DurableMailbox

    path = str(tmp_path / "claimed-mailbox.sqlite")
    mailbox = DurableMailbox(path)
    mailbox.send("inbox.agent", {"job": 1})
    first = mailbox.claim(lease_seconds=0.02)
    assert first["message"]["payload"] == '{"job":1}'
    assert mailbox.claim() is None
    assert mailbox.len() == 1

    time.sleep(0.04)
    second = mailbox.claim()
    assert second["message"]["seq"] == first["message"]["seq"]
    assert second["lease_token"] != first["lease_token"]
    assert not mailbox.ack(first["message"]["seq"], first["lease_token"])
    assert mailbox.ack(second["message"]["seq"], second["lease_token"])
    assert mailbox.stats()["len"] == 0
