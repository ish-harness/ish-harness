import asyncio, json
from dataclasses import asdict, dataclass, field
from pathlib import Path
from typing import Any, Optional, Union
from ish import _ish_core
from ish.primitives.agent import Agent
from ish.primitives.types import _BaseTypeMixin


def build_eval_artifact(cases: list[dict[str, Any]]) -> dict[str, Any]:
    try:
        return _ish_core.evaluate_case_suite_direct(cases)
    except Exception as exc:
        raise ValueError(
            f"Evaluation cases must contain finite JSON values: {exc}"
        ) from exc


def evaluate_eval_quality_gate(
    artifact: Union[str, dict[str, Any]], policy: dict[str, Any]
) -> dict[str, Any]:
    try:
        art = json.loads(artifact) if isinstance(artifact, str) else artifact
        return _ish_core.evaluate_eval_quality_gate_direct(art, policy)
    except Exception as exc:
        raise ValueError(
            f"Evaluation gate inputs must contain finite JSON values: {exc}"
        ) from exc


def aggregate_eval_artifact_by_tag(
    artifact: Union[str, dict[str, Any]],
) -> dict[str, Any]:
    try:
        art_obj = json.loads(artifact) if isinstance(artifact, str) else artifact
        req = json.dumps(
            {"artifact": art_obj},
            sort_keys=True,
            separators=(",", ":"),
            allow_nan=False,
        )
    except (TypeError, ValueError) as exc:
        raise ValueError(
            f"Evaluation artifact must contain finite JSON values: {exc}"
        ) from exc
    resp = json.loads(_ish_core.ish_invoke_json_py("eval.aggregate_by_tag", req))
    not resp.get("ok") and (_ for _ in ()).throw(
        ValueError(resp.get("error", "Rust tag aggregation failed"))
    )
    return resp["data"]


def _invoke_eval(operation: str, payload: dict[str, Any]) -> dict[str, Any]:
    response = json.loads(_ish_core.ish_invoke_json_py(operation, json.dumps(payload, separators=(",", ":"), allow_nan=False)))
    if not response.get("ok"):
        raise ValueError(response.get("error", f"{operation} failed"))
    return response["data"]


@dataclass(slots=True)
class EvalCase(_BaseTypeMixin):
    input: str
    id: Optional[str] = None
    expected_tools: Optional[list[str]] = None
    forbidden_tools: Optional[list[str]] = None
    expected_output_contains: Optional[str] = None
    expected_regex: Optional[str] = None
    max_turns: Optional[int] = None
    max_tokens: Optional[int] = None
    expected_output_schema: Optional[dict[str, Any]] = None
    expected_tool_sequence: Optional[list[str]] = None
    expected_tool_calls: Optional[list[dict[str, Any]]] = None

    def __post_init__(self):
        not self.id and setattr(self, "id", _ish_core.evaluation_case_id_py(self.input))


@dataclass(slots=True)
class CaseResult(_BaseTypeMixin):
    case_id: str
    passed: bool
    turns: int
    duration_ms: float
    tokens: int
    cost_usd: float
    tools_called: list[str]
    failure_reasons: list[str] = field(default_factory=list)
    output: str = ""


@dataclass(slots=True)
class EvalSuiteResult(_BaseTypeMixin):
    total: int
    passed: int
    failed: int
    accuracy_pct: float
    avg_duration_ms: float
    total_tokens: int
    total_cost_usd: float
    results: list[CaseResult] = field(default_factory=list)
    run_id: Optional[str] = None
    artifact: Optional[dict[str, Any]] = None


class AgentEvaluator:
    __init__ = lambda self, agent: (setattr(self, "agent", agent), None)[-1]

    async def _run_case_capture(self, case: EvalCase) -> tuple[CaseResult, dict[str, Any]]:
        case_payload = asdict(case)
        case_payload["id"] = case.id or "unknown"
        timer_handle = _invoke_eval("eval.run.record_case", {"start_timer": True})["timer_handle"]
        try:
            res = await self.agent.run(case.input)
        except asyncio.CancelledError:
            _invoke_eval("eval.run.record_case", {
                "case": case_payload,
                "agent_result": {"cancelled": True},
                "timer_handle": timer_handle,
            })
            raise
        except Exception as e:
            captured = _invoke_eval("eval.run.record_case", {
                "case": case_payload,
                "agent_result": {"execution_error": str(e)},
                "timer_handle": timer_handle,
            })
            result = {
                key: value
                for key, value in captured["result"].items()
                if key != "execution_error"
            }
            return CaseResult(**result), captured["capture"]
        try:
            history = [m.model_dump() for m in res.history]
            raw_result = {
                "content": res.content,
                "history": history,
                "total_tokens": res.total_tokens,
                "total_cost_usd": res.total_cost_usd,
            }
            captured = _invoke_eval("eval.run.record_case", {
                "case": case_payload,
                "agent_result": raw_result,
                "timer_handle": timer_handle,
            })
            return (
                CaseResult(**captured["result"]),
                captured["capture"],
            )
        except (TypeError, ValueError) as e:
            raise ValueError(
                f"Could not capture evaluation result as finite JSON: {e}"
            ) from e

    async def run_case(self, case: EvalCase) -> CaseResult:
        return (await self._run_case_capture(case))[0]

    async def run_cases(
        self,
        cases: list[Union[dict[str, Any], EvalCase]],
        concurrency: int = 4,
        *,
        store: Optional[Any] = None,
        run_id: Optional[str] = None,
        capture_artifact: bool = False,
        capture_inputs: bool = True,
    ) -> EvalSuiteResult:
        native_store = getattr(store, "_native", store) if store is not None else None
        handle = getattr(native_store, "handle", "") if store is not None else None
        raw_cases = [asdict(case) if isinstance(case, EvalCase) else case for case in cases]
        prepared = _invoke_eval("eval.run.prepare", {
            "cases": raw_cases,
            "concurrency": concurrency,
            "scheduler": True,
            "capture_artifact": capture_artifact,
            "capture_inputs": capture_inputs,
            **({"handle": handle, "run_id": run_id} if store is not None else {}),
        })
        run_handle = prepared["run_handle"]
        try:
            assignments = prepared["assignments"]
            # Run each initial Rust-issued slot until Rust returns no further assignment.
            async def _worker_loop(assignment: dict[str, Any]) -> None:
                current = assignment
                while current is not None:
                    case = EvalCase(**current["case"])
                    current = await self._run_scheduler_case(case, run_handle, current["assignment_id"])

            workers = [asyncio.create_task(_worker_loop(item)) for item in assignments]
            try:
                await asyncio.gather(*workers)
            except BaseException:
                # Do not terminalize Rust state while any callback worker can still
                # report an assignment. Cancel and drain siblings first.
                for worker in workers:
                    if not worker.done():
                        worker.cancel()
                await asyncio.gather(*workers, return_exceptions=True)
                raise
            finalized = _invoke_eval("eval.run.finish", {
                "run_handle": run_handle,
            })["result"]
            results = [CaseResult(**item) for item in finalized["results"]]
            artifact = finalized.get("artifact")
            return EvalSuiteResult(
                **{key: finalized[key] for key in ("total", "passed", "failed", "accuracy_pct", "avg_duration_ms", "total_tokens", "total_cost_usd")},
                results=results, run_id=run_id, artifact=artifact
            )
        except BaseException as exc:
            try:
                _invoke_eval("eval.run.finish", {
                    "status": "cancelled" if isinstance(exc, asyncio.CancelledError) else "failed",
                    "run_handle": run_handle,
                })
            except Exception as terminalization_error:
                exc.add_note(
                    "Rust failed to terminalize the evaluation run: "
                    f"{terminalization_error!r}"
                )
            raise

    async def _run_scheduler_case(
        self, case: EvalCase, run_handle: str, assignment_id: str
    ) -> Optional[dict[str, Any]]:
        case_payload = asdict(case)
        case_payload["id"] = case.id or "unknown"
        timer_handle = _invoke_eval("eval.run.record_case", {"start_timer": True})["timer_handle"]
        try:
            res = await self.agent.run(case.input)
            raw_result = {
                "content": res.content,
                "history": [message.model_dump() for message in res.history],
                "total_tokens": res.total_tokens,
                "total_cost_usd": res.total_cost_usd,
            }
        except asyncio.CancelledError:
            _invoke_eval("eval.run.record_case", {
                "run_handle": run_handle, "assignment_id": assignment_id,
                "case": case_payload, "agent_result": {"cancelled": True},
                "timer_handle": timer_handle,
            })
            raise
        except Exception as error:
            raw_result = {"execution_error": str(error)}
        recorded = _invoke_eval("eval.run.record_case", {
            "run_handle": run_handle, "assignment_id": assignment_id,
            "case": case_payload, "agent_result": raw_result,
            "timer_handle": timer_handle,
        })
        return recorded.get("next_assignment")

    async def reexecute_artifact(
        self,
        artifact: Union[str, dict[str, Any]],
        concurrency: int = 4,
        *,
        store: Optional[Any] = None,
        run_id: Optional[str] = None,
    ) -> EvalSuiteResult:
        raw = json.loads(artifact) if isinstance(artifact, str) else artifact
        replay = _invoke_eval(
            "eval.replay_artifact",
            {"artifact": raw, "require_replayable": True},
        )
        cases = [EvalCase(**case) for case in replay["cases"]]
        return await self.run_cases(
            cases,
            concurrency=concurrency,
            store=store,
            run_id=run_id,
            capture_artifact=True,
            capture_inputs=True,
        )

    async def run_jsonl(
        self, jsonl_path: Union[str, Path], concurrency: int = 4
    ) -> EvalSuiteResult:
        not (p := Path(jsonl_path)).exists() and (_ for _ in ()).throw(
            FileNotFoundError(f"File not found: {p}")
        )
        cases = _invoke_eval("eval.parse_jsonl", {"text": p.read_text(encoding="utf-8")})["cases"]
        return await self.run_cases([EvalCase(**case) for case in cases], concurrency=concurrency)

    def print_scoreboard(
        self, suite_result: EvalSuiteResult, console: Optional[Any] = None
    ) -> None:
        from rich.console import Console
        result = suite_result.model_dump() if hasattr(suite_result, "model_dump") else suite_result.__dict__
        c = console or Console()
        c.print(_invoke_eval("eval.format_scoreboard", {"suite": result})["scoreboard"])


def replay_eval_artifact(artifact: Union[str, dict[str, Any]]) -> dict[str, Any]:
    val = json.loads(artifact) if isinstance(artifact, str) else artifact
    return _invoke_eval("eval.replay_artifact", {"artifact": val})["artifact"]


def diff_eval_artifacts(
    before: Union[str, dict[str, Any]], after: Union[str, dict[str, Any]]
) -> dict[str, Any]:
    try:
        return _ish_core.diff_eval_artifacts_direct(
            json.loads(before) if isinstance(before, str) else before,
            json.loads(after) if isinstance(after, str) else after,
        )
    except Exception as exc:
        raise ValueError(
            f"Evaluation artifact must contain finite JSON values: {exc}"
        ) from exc
