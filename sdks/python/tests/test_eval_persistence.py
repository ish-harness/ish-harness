import asyncio

import pytest

from ish import (
    Agent,
    AgentEvaluator,
    EvalCase,
    MockModel,
    ModelResponse,
    SQLiteLogger,
    ConnectorPersistence,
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
    with pytest.raises(ValueError, match="digest mismatch"):
        replay_eval_artifact(changed)

    tampered_report = dict(artifact)
    tampered_report["aggregate"] = {**artifact["aggregate"], "passed": 0}
    with pytest.raises(ValueError, match="digest mismatch"):
        replay_eval_artifact(tampered_report)

    with pytest.raises(ValueError, match="version 1 lacks replay inputs"):
        replay_eval_artifact({"artifact_version": 1})


@pytest.mark.asyncio
async def test_agent_evaluator_uses_shared_failure_shape_and_preserves_cancellation():
    class FailedAgent:
        async def run(self, _prompt):
            raise RuntimeError("é" * 4100)

    result = await AgentEvaluator(FailedAgent()).run_case(
        EvalCase(input="Fail", id="failed-case")
    )
    assert result.case_id == "failed-case"
    assert result.passed is False
    assert len(result.failure_reasons[0]) == len("Execution exception: ") + 4096

    class CancelledAgent:
        async def run(self, _prompt):
            raise asyncio.CancelledError()

    with pytest.raises(asyncio.CancelledError):
        await AgentEvaluator(CancelledAgent()).run_case(EvalCase(input="Cancel"))


@pytest.mark.asyncio
async def test_agent_evaluator_propagates_cancellation_during_an_active_case():
    started = asyncio.Event()

    class BlockingAgent:
        async def run(self, _prompt):
            started.set()
            await asyncio.Future()
            raise AssertionError("the cancelled case should not resume")

    active = asyncio.create_task(
        AgentEvaluator(BlockingAgent()).run_case(EvalCase(input="Cancel while running"))
    )
    await started.wait()
    active.cancel()
    with pytest.raises(asyncio.CancelledError):
        await active


@pytest.mark.asyncio
async def test_agent_evaluator_suite_cancellation_stops_all_active_cases():
    started_count = 0
    stopped_count = 0
    all_started = asyncio.Event()
    all_stopped = asyncio.Event()

    class BlockingAgent:
        async def run(self, _prompt):
            nonlocal started_count, stopped_count
            started_count += 1
            if started_count == 2:
                all_started.set()
            try:
                await asyncio.Future()
            finally:
                stopped_count += 1
                if stopped_count == 2:
                    all_stopped.set()

    suite = asyncio.create_task(
        AgentEvaluator(BlockingAgent()).run_cases(
            [EvalCase(input="one"), EvalCase(input="two")], concurrency=2
        )
    )
    await asyncio.wait_for(all_started.wait(), timeout=2)
    suite.cancel()
    with pytest.raises(asyncio.CancelledError):
        await suite
    await asyncio.wait_for(all_stopped.wait(), timeout=2)
    assert started_count == stopped_count == 2


@pytest.mark.asyncio
async def test_agent_evaluator_cancellation_releases_rust_run_claim():
    store = SQLiteLogger()
    started = asyncio.Event()

    class BlockingAgent:
        async def run(self, _prompt):
            started.set()
            await asyncio.Future()

    task = asyncio.create_task(
        AgentEvaluator(BlockingAgent()).run_cases(
            [EvalCase(id="cancelled", input="wait")],
            store=store,
            run_id="cancelled-evaluation",
        )
    )
    await asyncio.wait_for(started.wait(), timeout=2)
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task

    store.claim_eval_run("cancelled-evaluation")
    assert store.release_eval_run_claim("cancelled-evaluation") is True
    await store.close()


@pytest.mark.asyncio
async def test_agent_evaluator_claims_run_id_before_callbacks_across_sqlite_handles(
    tmp_path,
):
    from types import SimpleNamespace

    path = str(tmp_path / "eval-run-claim.sqlite")
    first_store = SQLiteLogger(path)
    second_store = SQLiteLogger(path)
    started = asyncio.Event()
    release = asyncio.Event()
    second_calls = 0

    class BlockingAgent:
        async def run(self, _prompt):
            started.set()
            await release.wait()
            return SimpleNamespace(
                content="answer", history=[], total_tokens=1, total_cost_usd=0.0
            )

    class CountingAgent:
        async def run(self, _prompt):
            nonlocal second_calls
            second_calls += 1
            return SimpleNamespace(
                content="answer", history=[], total_tokens=1, total_cost_usd=0.0
            )

    first = asyncio.create_task(
        AgentEvaluator(BlockingAgent()).run_cases(
            [EvalCase(input="first", expected_output_contains="answer")],
            store=first_store,
            run_id="shared-run-id",
        )
    )
    await asyncio.wait_for(started.wait(), timeout=2)
    with pytest.raises(ValueError, match="already in progress"):
        await AgentEvaluator(CountingAgent()).run_cases(
            [EvalCase(input="second")], store=second_store, run_id="shared-run-id"
        )
    assert second_calls == 0
    release.set()
    result = await asyncio.wait_for(first, timeout=2)
    assert result.passed == 1
    assert result.artifact == first_store.get_eval_run("shared-run-id")


@pytest.mark.asyncio
async def test_agent_evaluator_uses_connector_persistence_for_rust_owned_run_lifecycle():
    class MemoryConnector:
        def __init__(self):
            self.rows = {}

        def get(self, collection, key):
            return self.rows.get((collection, key))

        def put(self, collection, key, record):
            self.rows[(collection, key)] = record

        def put_if(self, collection, key, record, expected_revision):
            current = self.rows.get((collection, key))
            if expected_revision is None:
                if current is not None:
                    return False
            elif current is None or current.get("revision") != expected_revision:
                return False
            self.rows[(collection, key)] = record
            return True

        def query(self, collection, filters, order_by, descending, limit):
            values = [
                row
                for (name, _), row in self.rows.items()
                if name == collection and all(row.get(k) == v for k, v in filters.items())
            ]
            if order_by:
                values.sort(key=lambda row: row.get(order_by), reverse=descending)
            return values[:limit] if limit is not None else values

        def delete(self, collection, key):
            return self.rows.pop((collection, key), None) is not None

    connector = MemoryConnector()
    persistence = ConnectorPersistence(connector, wal_mode="Memory")

    class AnswerAgent:
        async def run(self, _prompt):
            from types import SimpleNamespace

            return SimpleNamespace(
                content="answer 42", history=[], total_tokens=2, total_cost_usd=0.0
            )

    try:
        suite = await AgentEvaluator(AnswerAgent()).run_cases(
            [EvalCase(input="answer", expected_output_contains="42")],
            store=persistence,
            run_id="connector-evaluation-run",
            capture_inputs=False,
        )
        assert suite.passed == 1
        assert suite.artifact["source_cases"][0].get("input") is None
        assert persistence.get_eval_run("connector-evaluation-run") is not None
    finally:
        await persistence.close()


@pytest.mark.asyncio
async def test_agent_evaluator_run_cases_returns_rust_execution_failure_result():
    class FailedAgent:
        async def run(self, _prompt):
            raise RuntimeError("provider callback failed")

    result = await AgentEvaluator(FailedAgent()).run_cases(
        [EvalCase(input="Fail", id="scheduled-failure")]
    )

    assert result.failed == 1
    assert result.results[0].passed is False
    assert result.results[0].failure_reasons == [
        "Execution exception: provider callback failed"
    ]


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
    with pytest.raises(ValueError, match="does not match source_cases"):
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
    with pytest.raises(ValueError, match="Unsupported gate policy field"):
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
    with pytest.raises(ValueError, match="does not match source_cases"):
        aggregate_eval_artifact_by_tag(tampered)


@pytest.mark.asyncio
async def test_agent_evaluator_persists_and_reopens_replayable_artifact(tmp_path):
    path = tmp_path / "evaluations.sqlite"
    writer = SQLiteLogger(db_path=str(path))
    evaluator = AgentEvaluator(
        Agent(model=MockModel([ModelResponse(content="answer 42")]), tools=[])
    )

    result = await evaluator.run_cases(
        [EvalCase(id="answer", input="question", expected_output_contains="42")],
        concurrency=0,
        store=writer,
        run_id="nightly-run-1",
    )

    assert result.passed == 1
    assert result.run_id == "nightly-run-1"
    assert result.artifact["cases"][0]["result"]["passed"] is True
    reader = SQLiteLogger(db_path=str(path))
    stored = reader.get_eval_run("nightly-run-1")
    assert stored == result.artifact
    assert stored["source_cases"][0]["input"] == "question"
    assert replay_eval_artifact(stored) == result.artifact
    summaries = reader.list_eval_runs()
    assert len(summaries) == 1
    assert summaries[0] == {
        "run_id": "nightly-run-1",
        "created_at": summaries[0]["created_at"],
        "input_sha256": stored["input_sha256"],
        "report_sha256": stored["report_sha256"],
        "total": 1,
        "passed": 1,
        "failed": 0,
    }
    assert summaries[0]["created_at"] > 0

    reexecutor = AgentEvaluator(
        Agent(model=MockModel([ModelResponse(content="answer 43")]), tools=[])
    )
    rerun = await reexecutor.reexecute_artifact(
        stored,
        store=reader,
        run_id="nightly-run-2",
    )
    assert rerun.artifact["source_cases"][0]["input"] == "question"
    diff = diff_eval_artifacts(stored, rerun.artifact)
    assert diff["changed"][0]["id"] == "answer"
    assert diff["changed"][0]["passed_from"] is True
    assert diff["changed"][0]["passed_to"] is False

    calls_before_duplicate = len(evaluator.agent.model.call_history)
    with pytest.raises(ValueError, match="already exists|duplicate"):
        await evaluator.run_cases(
            [EvalCase(id="answer", input="question", expected_output_contains="42")],
            store=writer,
            run_id="nightly-run-1",
        )
    assert len(evaluator.agent.model.call_history) == calls_before_duplicate


@pytest.mark.asyncio
async def test_agent_evaluator_preflights_ids_and_store_before_model_calls():
    model = MockModel([ModelResponse(content="unused")])
    evaluator = AgentEvaluator(Agent(model=model, tools=[]))

    with pytest.raises(ValueError, match="Duplicate evaluation case id"):
        await evaluator.run_cases(
            [
                EvalCase(id="same", input="first"),
                EvalCase(id="same", input="second"),
            ]
        )
    with pytest.raises(ValueError, match="Invalid persistence handle"):
        await evaluator.run_cases(
            [EvalCase(id="one", input="question")], store=object(), run_id="run"
        )
    with pytest.raises(
        ValueError, match="invalid value for assertion 'expected_tools'"
    ):
        await evaluator.run_cases(
            [EvalCase(id="typed", input="question", expected_tools=["ok", 1])]
        )
    with pytest.raises(ValueError, match="concurrency must be an integer"):
        await evaluator.run_cases(
            [EvalCase(id="fractional", input="question")], concurrency=1.5
        )

    assert model.call_history == []


@pytest.mark.asyncio
async def test_agent_evaluator_reexecute_requires_captured_source_input():
    model = MockModel()
    evaluator = AgentEvaluator(Agent(model=model, tools=[]))
    artifact = build_eval_artifact(
        [
            {
                "id": "offline-only",
                "observed": {"content": "captured", "history": []},
                "expected": {},
            }
        ]
    )
    with pytest.raises(
        ValueError, match="re-execution requires an artifact created with input capture"
    ):
        await evaluator.reexecute_artifact(artifact)

    no_input = await evaluator.run_cases(
        [EvalCase(id="private-prompt", input="do not retain")],
        capture_artifact=True,
        capture_inputs=False,
    )
    assert "input" not in no_input.artifact["source_cases"][0]
    model.call_history.clear()
    with pytest.raises(
        ValueError, match="re-execution requires an artifact created with input capture"
    ):
        await evaluator.reexecute_artifact(no_input.artifact)

    unsupported = build_eval_artifact(
        [
            {
                "id": "future-case",
                "input": "original prompt",
                "observed": {"content": "captured", "history": []},
                "expected": {"future_assertion": "value"},
            }
        ]
    )
    with pytest.raises(ValueError, match="unsupported assertions"):
        await evaluator.reexecute_artifact(unsupported)
    assert model.call_history == []
