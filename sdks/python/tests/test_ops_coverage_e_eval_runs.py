"""Claimed eval-run storage reaches Rust through the persistence wrappers."""

import pytest

import json

from ish import EvaluationClient
from ish.evaluation import build_eval_artifact
from ish.integrations.persistence import PersistenceStore


def test_eval_run_claim_release_and_save_claimed(tmp_path):
    logger = PersistenceStore(path=str(tmp_path / "runs.db"))
    artifact = build_eval_artifact(
        [{"id": "c", "observed": {"content": "ok", "history": [], "total_tokens": 1}, "expected": {"expected_output_contains": "ok"}}]
    )
    evaluation, handle, text = EvaluationClient(), logger.handle, json.dumps(artifact)
    evaluation.claim_run(handle, "run-1")
    saved = evaluation.save_claimed_run(handle, "run-1", text)
    assert isinstance(saved, dict)
    assert evaluation.release_run_claim(handle, "run-1") in (True, False)
    evaluation.claim_run(handle, "run-2")
    assert evaluation.release_run_claim(handle, "run-2") is True
    with pytest.raises(Exception):
        evaluation.save_claimed_run(handle, "never-claimed", text)
