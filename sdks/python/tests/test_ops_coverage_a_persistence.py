"""Public-wrapper coverage for persistence, workflow and cycle-detector ABI operations."""

import json
from types import SimpleNamespace

import pytest
from ish.errors import IshError

from ish import CycleDetector
from ish import DurableWorkflow, PersistenceStore


def _intent(key: str) -> dict:
    return {
        "intent_id": "intent-a",
        "step_id": "step-a",
        "idempotency_key": key,
        "tool_name": "charge",
        "arguments_json": "{}",
        "capability_tier": "Neither",
        "status": "PendingIntent",
        "created_at": 1.0,
        "updated_at": 1.0,
        "result_json": None,
        "error_message": None,
    }


def test_irreversible_intent_claim_and_lookup_by_key(tmp_path):
    logger = PersistenceStore(path=str(tmp_path / "intent.db"))
    claim = logger.claim_irreversible_intent(_intent("key-1"))
    assert isinstance(claim, dict)
    found = logger.get_intent_by_idempotency_key(idempotency_key="key-1")
    assert found is not None
    assert logger.get_intent_by_idempotency_key(idempotency_key="missing") is None
    logger.close()


def test_await_durable_ack_after_flush(tmp_path):
    logger = PersistenceStore(path=str(tmp_path / "ack.db"))
    logger.start_trace(trace_id="t-ack", agent_name="agent")
    logger.flush()
    logger.await_durable_ack(0, timeout_ms=1000.0)
    logger.close()


def test_step_snapshot_get_and_span_list(tmp_path):
    logger = PersistenceStore(path=str(tmp_path / "step.db"))
    logger.save_step(
        snapshot_id="snap-g", workflow_id="wf-g", step_name="step", status="completed",
        input={"a": 1}, output={"b": 2},
    )
    row = logger.get_step(snapshot_id="snap-g")
    assert row is not None
    assert logger.get_step(snapshot_id="nope") is None
    logger.start_trace(trace_id="t-span", agent_name="agent")
    logger.log_span("sp-1", "t-span", "e", entity_type="tool", output={"ok": True}, duration_ms=1.0)
    spans = logger.list_spans("t-span")
    assert [s["span_id"] for s in spans] == ["sp-1"]
    logger.close()


def test_reject_pending_workflow_step(tmp_path):
    logger = PersistenceStore(path=str(tmp_path / "reject.db"))
    logger.save_step(
        snapshot_id="snap-r", workflow_id="wf-r", step_name="step", status="pending_approval",
        input={"x": 1},
    )
    workflow = DurableWorkflow.with_persistence_store(logger, "wf-r")
    workflow.reject("snap-r", feedback="not allowed")
    with pytest.raises(IshError, match="Workflow approval snapshot 'missing' was not found"):
        workflow.reject("missing")
    workflow.close()
    logger.close()


def test_cycle_detector_payload_events_and_history():
    detector = CycleDetector(max_repeated_calls=2, window_size=10)
    first = detector.record_event("t", payload_json='{"a":1}')
    assert first["cycle"] is False
    second = detector.record_event("t", payload_json='{"a":1}')
    assert second["cycle"] is True
    assert detector.history()
