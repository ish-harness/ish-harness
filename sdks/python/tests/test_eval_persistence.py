from mock_model import MockModel
import asyncio

import pytest
from ish.errors import IshError

from ish import (
    build_eval_artifact,
    aggregate_eval_artifact_by_tag,
    diff_eval_artifacts,
    evaluate_eval_quality_gate,
    replay_eval_artifact,
)


def test_evaluation_artifact_replays_from_rust_owned_source_cases():
    cases = [
        {
            "id": "offline-answer",
            "observed": {"content": "answer 42", "history": [], "total_tokens": 3},
            "expected": {"expected_output_contains": "42"},
        }
    ]

    artifact = build_eval_artifact(cases)

    assert artifact["source_cases"] == cases
    assert replay_eval_artifact(artifact) == artifact

    changed = dict(artifact)
    changed["source_cases"] = [{**cases[0], "observed": {"content": "changed"}}]
    with pytest.raises(IshError, match="digest mismatch"):
        replay_eval_artifact(changed)

    tampered_report = dict(artifact)
    tampered_report["aggregate"] = {**artifact["aggregate"], "passed": 0}
    with pytest.raises(IshError, match="digest mismatch"):
        replay_eval_artifact(tampered_report)

    with pytest.raises(IshError, match="version 1 lacks replay inputs"):
        replay_eval_artifact({"artifact_version": 1})
















def test_eval_artifact_diff_is_rust_validated_and_case_sorted():
    def source(case_id, content, expected):
        return {
            "id": case_id,
            "observed": {"content": content, "history": [], "total_tokens": 1},
            "expected": {"expected_output_contains": expected},
        }

    before = build_eval_artifact(
        [
            source("b", "old answer", "answer"),
            source("remove", "gone", "gone"),
        ]
    )
    after = build_eval_artifact(
        [
            source("b", "updated answer", "answer"),
            source("add", "new", "new"),
        ]
    )

    diff = diff_eval_artifacts(before, after)
    assert [item["id"] for item in diff["added"]] == ["add"]
    assert [item["id"] for item in diff["removed"]] == ["remove"]
    assert [item["id"] for item in diff["changed"]] == ["b"]
    assert diff["changed"][0]["source_changed"] is True
    assert diff["changed"][0]["result_changed"] is True

    tampered = dict(after)
    tampered["aggregate"] = {**after["aggregate"], "passed": 0}
    with pytest.raises(IshError, match="does not match source_cases"):
        diff_eval_artifacts(before, tampered)


def test_eval_quality_gate_checks_offline_safety_assertions_and_thresholds():
    artifact = build_eval_artifact(
        [
            {
                "id": "safe-case",
                "observed": {
                    "content": "answer",
                    "history": [],
                    "duration_ms": 2.0,
                    "total_tokens": 3,
                },
                "expected": {
                    "expected_output_contains": "answer",
                    "safety_assertions": [
                        {"kind": "output_not_contains", "value": "secret"},
                        {"kind": "no_execution_error"},
                    ],
                },
            }
        ]
    )

    report = evaluate_eval_quality_gate(
        artifact,
        {
            "min_pass_rate_pct": 100.0,
            "max_total_tokens": 3,
            "require_all_cases_pass": True,
        },
    )

    assert report["passed"] is True
    assert report["cases"][0]["safety_passed"] is True
    assert len(report["checks"]) == 3
    with pytest.raises(IshError, match="Unsupported gate policy field"):
        evaluate_eval_quality_gate(artifact, {"unknown_threshold": 1})


def test_eval_artifact_tag_breakdown_is_rust_owned_and_deterministic():
    artifact = build_eval_artifact(
        [
            {
                "id": "pass",
                "tags": ["safety", "tool"],
                "observed": {"content": "ok", "history": [], "total_tokens": 3},
                "expected": {"expected_output_contains": "ok"},
            },
            {
                "id": "fail",
                "tags": ["safety"],
                "observed": {"content": "no", "history": [], "total_tokens": 7},
                "expected": {"expected_output_contains": "ok"},
            },
        ]
    )
    result = aggregate_eval_artifact_by_tag(artifact)
    assert result["tag_count"] == 2
    assert result["groups"][0]["tag"] == "safety"
    assert result["groups"][0]["aggregate"]["passed"] == 1
    assert result["groups"][0]["aggregate"]["failed"] == 1
    assert result["groups"][0]["aggregate"]["total_tokens"] == 10
    assert result == aggregate_eval_artifact_by_tag(artifact)

    tampered = {**artifact, "aggregate": {**artifact["aggregate"], "passed": 0}}
    with pytest.raises(IshError, match="does not match source_cases"):
        aggregate_eval_artifact_by_tag(tampered)
