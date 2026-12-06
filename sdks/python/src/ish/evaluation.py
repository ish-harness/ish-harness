import json
from dataclasses import dataclass, field
from typing import Any, Optional, Union
from ish import _ish_core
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
