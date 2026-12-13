from __future__ import annotations

import copy
import importlib.util
import json
from pathlib import Path
import sys

import pytest


ROOT = Path(__file__).resolve().parents[3]
MODULE_PATH = ROOT / "sdks/generator/surface_spec.py"
SPEC = importlib.util.spec_from_file_location("surface_spec", MODULE_PATH)
assert SPEC and SPEC.loader
surface_spec = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = surface_spec
SPEC.loader.exec_module(surface_spec)


def write_surface(tmp_path: Path, doc: dict) -> Path:
    path = tmp_path / "surface.json"
    path.write_text(json.dumps(doc), encoding="utf-8")
    return path


def test_checked_in_surface_loads_and_matches_abi() -> None:
    surface = surface_spec.SurfaceSpec.load()
    assert len(surface.objects) > 0
    assert len(surface.features) > 0
    assert surface.agent_contract.rust_compose_operation == "agent.request.compose"
    assert surface.agent_contract.rust_planner_operation == "agent.request.plan"
    assert len(surface.agent_contract.call_forms) == 7
    assert len(surface.agent_contract.registrations) == 3
    assert len(surface.error_records) == 41


def test_mechanical_naming_across_five_sdks() -> None:
    assert surface_spec.type_name("python", "ish_client") == "IshClient"
    assert surface_spec.type_name("go", "ish_client") == "Client"
    assert surface_spec.type_name("csharp", "storage_connector", interface=True) == "IStorageConnector"
    assert surface_spec.type_name("java", "storage_connector", interface=True) == "StorageConnector"
    assert surface_spec.member_name("python", "stream_sse", is_async=True) == "stream_sse_async"
    assert surface_spec.member_name("typescript", "stream_sse", is_async=True) == "streamSseAsync"
    assert surface_spec.member_name("java", "stream_sse", is_async=True) == "streamSseAsync"
    assert surface_spec.member_name("go", "stream_sse", is_async=True) == "StreamSseAsync"
    assert surface_spec.member_name("csharp", "stream_sse", is_async=True) == "StreamSseAsync"
    assert surface_spec.error_type_name("python", "BudgetExceeded") == "BudgetExceededError"
    assert surface_spec.error_type_name("csharp", "BudgetExceeded") == "BudgetExceededException"
    assert surface_spec.error_type_name("java", "BudgetExceeded") == "BudgetExceededException"


@pytest.mark.parametrize(
    ("mutate", "message"),
    [
        (lambda doc: (doc["features"].append(copy.deepcopy(doc["features"][0])), doc.update(feature_count=doc["feature_count"] + 1)), "duplicate feature"),
        (lambda doc: doc["features"][0]["rust_operations"].append("not.an.operation"), "unknown operations"),
        (lambda doc: doc["objects"][0].update(name="NotSnake"), "does not match"),
        (lambda doc: doc.update(feature_count=1), "declares 1"),
    ],
)
def test_surface_relations_are_rejected(tmp_path: Path, mutate, message: str) -> None:
    doc = json.loads(surface_spec.SURFACE_JSON.read_text(encoding="utf-8"))
    mutate(doc)
    with pytest.raises(surface_spec.SurfaceSpecError, match=message):
        surface_spec.SurfaceSpec.load(surface_path=write_surface(tmp_path, doc))
