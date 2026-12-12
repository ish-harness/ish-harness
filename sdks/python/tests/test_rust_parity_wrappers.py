"""Typed Python wrappers for Rust ABI operations that other SDKs already expose.

Each wrapper only forwards to Rust; these tests check the round trip and that
the result matches what the Rust operation produces.
"""

import asyncio
import json

import pytest
from ish.errors import IshError
from ish import IshClient

from ish import _ish_core
from ish.evaluation import (
    aggregate_eval_results,
    assert_eval_case,
    build_eval_artifact,
    evaluate_eval_case,
    format_eval_scoreboard,
    normalize_eval_concurrency,
    parse_eval_jsonl,
    run_eval_suite,
    validate_eval_cases,
)
from ish.events import EventBus
from ish.integrations.persistence import PersistenceStore
from ish.primitives.permissions import PermissionsManager, SecurityClient
from ish.skills import SkillCatalog


def test_eval_case_helpers_round_trip_through_rust():
    cases = parse_eval_jsonl('{"input":"hi"}\n{"input":"yo","id":"b"}')
    assert [case["input"] for case in cases] == ["hi", "yo"]
    assert cases[1]["id"] == "b"
    assert validate_eval_cases(cases) == cases
    assert normalize_eval_concurrency(3) == 3
    assert normalize_eval_concurrency() >= 1
    with pytest.raises(IshError, match="Invalid evaluation JSONL at line 1: expected ident at line 1 column 2"):
        parse_eval_jsonl("not json")


def test_eval_assertions_cases_and_aggregation():
    passed = assert_eval_case({"content": "hello world", "expected_output_contains": "hello"})
    assert passed["passed"] is True
    failed = assert_eval_case({"content": "nope", "expected_output_contains": "hello"})
    assert failed["passed"] is False and failed["failures"]
    result = evaluate_eval_case({"case": {"input": "x", "expected_output_contains": "ok"}, "content": "ok"})
    assert result["passed"] is True
    summary = aggregate_eval_results([result, {**result, "passed": False}])
    assert summary["total"] == 2 and summary["passed"] == 1 and summary["failed"] == 1


def test_eval_suite_and_scoreboard():
    cases = [
        {
            "id": "offline-answer",
            "observed": {"content": "answer 42", "history": [], "total_tokens": 3},
            "expected": {"expected_output_contains": "42"},
        }
    ]
    suite = run_eval_suite({"cases": cases})
    assert suite == build_eval_artifact(cases)
    board = format_eval_scoreboard(suite)
    assert isinstance(board, str) and board


def test_event_bus_delivery_failures_are_readable_and_clearable():
    bus = EventBus()
    assert bus.delivery_failures() == []
    bus.clear_delivery_failures()
    assert bus.delivery_failures() == []


def test_permissions_check_tool_call_and_network_domain():
    manager = PermissionsManager(rules=[])
    try:
        decision = manager.check_tool_call(tool_name="read_file", input_payload={"path": "/tmp/x"})
        assert isinstance(decision, dict)
    finally:
        manager.close()
    security = SecurityClient()
    assert security.check_domain(url="https://api.example.com/v1", allowed_domains=["*.example.com"]) is True
    assert security.check_domain(url="https://blocked.test/v1", allowed_domains=["*.example.com"]) is False
    assert security.check_domain(url="https://any.test/v1", allowed_domains=[], default_allow=True) is True


def test_skill_activation_format_comes_from_rust():
    formatted = SkillCatalog().format_activation(name="demo", content="body text", include_content=True, tools=["a"])
    assert "Active Skill: demo" in formatted["prompt_block"]
    assert "body text" in formatted["prompt_block"]
    assert "demo" in formatted["confirmation"]


def test_cycle_detector_before_tool_message_matches_rust_wording():
    from ish import CycleDetector

    detector = CycleDetector(max_repeated_calls=2, window_size=10)
    first = detector.before_tool(tool_name="t", payload={})
    assert first["cycle"] is False
    assert first["message"] == "Infinite cycle detected: Tool 't' invoked 1 times with identical arguments."
    second = detector.before_tool(tool_name="t", payload={}, action="warn")
    assert second["cycle"] is True
    assert second["message"] == "Warning: Tool 't' invoked 2 times identically."


def test_workflow_approve_moves_a_pending_step_to_approved(tmp_path):
    async def scenario():
        logger = PersistenceStore(path=str(tmp_path / "approve.db"))
        from ish import DurableWorkflow

        logger.save_step(
            snapshot_id="snap-1", workflow_id="wf-1", step_name="step-a",
            status="pending_approval", input={"x": 1},
        )
        workflow = DurableWorkflow.with_persistence_store(logger, "wf-1")
        workflow.approve("snap-1")
        with pytest.raises(IshError, match="Workflow snapshot 'snap-1' is 'approved', not pending approval"):
            workflow.approve("snap-1")
        with pytest.raises(IshError, match="Workflow approval snapshot 'missing' was not found"):
            workflow.approve("missing")
        workflow.close()

    asyncio.run(scenario())


def test_server_events_route_streams_events_published_on_an_event_bus():
    from ish import AgentHttpServer, HttpAgentAdapter

    bus = EventBus()

    async def events(topic):
        subscription = bus.subscribe(pattern=topic)
        try:
            while True:
                polled = await bus.poll_async(subscription, wait_ms=100)
                for message in polled["messages"]:
                    yield {"topic": topic, "data": json.loads(message)}
        finally:
            bus.unsubscribe(subscription)

    async def run(prompt):
        return prompt

    async def scenario():
        server = AgentHttpServer(IshClient(), HttpAgentAdapter(run=run, events=events), {"port": 0})
        port = server.start()["port"]
        try:
            reader, writer = await asyncio.open_connection("127.0.0.1", port)
            writer.write(b"GET /events?topic=sensor.* HTTP/1.1\r\nHost: x\r\nAccept: text/event-stream\r\n\r\n")
            await writer.drain()
            head = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), 5)
            assert b"200" in head.split(b"\r\n")[0]
            await asyncio.sleep(0.2)
            bus.publish("sensor.temp", payload={"c": 3})
            seen = b""
            while b"sensor" not in seen:
                chunk = await asyncio.wait_for(reader.read(512), 5)
                assert chunk, f"the server closed the stream before the event: {seen!r}"
                seen += chunk
            assert b'"c"' in seen
            writer.close()
        finally:
            await server.stop()

    asyncio.run(scenario())
