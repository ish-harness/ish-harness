"""Public-wrapper tests asserting Rust's exact answers for operations behind the native classes.

The native classes reach Rust through the C ABI dispatcher; ``ISH_ABI_MUTATE`` poisons their results there, so these tests fail if a wrapper stops returning what Rust produced.
"""


import json

from ish import EvaluationClient
from ish.evaluation import build_eval_artifact
from ish.integrations.persistence import PersistenceStore
from ish import MetricsInterceptor
from ish.primitives.permissions import DataPlanePolicy


def test_data_plane_policy_sanitize_redacts_exactly():
    policy = DataPlanePolicy(rules=[], mask_secrets=True, mask_pii=True)
    payload = "mail a@b.com key sk-abcdefghijklmnopqrstuvwxyz123456 phone 555-123-4567"
    assert policy.sanitize(payload=payload) == "mail [REDACTED_EMAIL] key [REDACTED_KEY] phone [REDACTED_PHONE]"


def test_metrics_interceptor_lifecycle_counts():
    metrics = MetricsInterceptor()
    metrics.on_lifecycle({"event": "after_tool", "context": {"entity_type": "tool", "duration_ms": 4.0}})
    metrics.on_lifecycle({"event": "tool_error", "context": {}})
    assert metrics.metrics() == {"calls": {"tool": 1}, "errors": 1, "total_duration_ms": 4.0}
    assert (metrics.call_counts(), metrics.errors_count(), metrics.total_duration_ms()) == ({"tool": 1}, 1, 4.0)


def test_intent_update_returns_rust_sequence(tmp_path):
    logger = PersistenceStore(path=str(tmp_path / "intent.db"))
    logger.save_intent({
        "intent_id": "i1", "step_id": "s1", "idempotency_key": "k1", "tool_name": "tool",
        "arguments_json": "{}", "capability_tier": "StatusLookup",
    })
    assert logger.update_intent_status(intent_id="i1", status="CommittedIntent") == 2
    assert logger.update_intent_status(intent_id="i1", status="Completed", result_json='{"a":1}') == 3


def test_eval_run_save_get_list_round_trip(tmp_path):
    logger = PersistenceStore(path=str(tmp_path / "runs.db"))
    artifact = build_eval_artifact(
        [{"id": "c", "observed": {"content": "ok", "history": [], "total_tokens": 1}, "expected": {"expected_output_contains": "ok"}}]
    )
    evaluation = EvaluationClient()
    evaluation.save_run(logger.handle, "r1", json.dumps(artifact))
    assert json.loads(evaluation.get_run(logger.handle, "r1")) == artifact
    assert evaluation.get_run(logger.handle, "missing") is None
    (row,) = evaluation.list_runs(logger.handle)
    assert (row["run_id"], row["total"], row["passed"], row["failed"]) == ("r1", 1, 1, 0)


def test_persistence_diagnostics_record_exact_fields(tmp_path):
    logger = PersistenceStore(path=str(tmp_path / "diag.db"))
    logger.record_diagnostic(operation="op", error_type="Err", message="msg", timestamp=12.5)
    assert logger.diagnostics() == {
        "diagnostics": [{"error_type": "Err", "message": "msg", "operation": "op", "timestamp": 12.5}]
    }
