"""Regression tests for Go public API AST extraction."""

import importlib.util
from pathlib import Path


ROOT = Path(__file__).resolve().parents[3]
INVENTORY_PATH = ROOT / "sdks/conformance/public_api_inventory.py"
SPEC = importlib.util.spec_from_file_location("public_api_inventory", INVENTORY_PATH)
assert SPEC is not None and SPEC.loader is not None
inventory = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(inventory)


def test_go_surface_extracts_types_methods_fields_and_parameters() -> None:
    rows = inventory.go_surface()
    assert rows, "go_surface returned no declarations"
    by_type = {row["type"]: row for row in rows if row.get("type") is not None}
    for required_type in ("IshClient", "AgentRunRequest", "ContextStore", "PersistenceStore", "DurableWorkflow"):
        assert required_type in by_type, f"missing Go exported type {required_type}"

    client_methods = {m["name"]: m for m in by_type["IshClient"]["members"] if m["kind"] == "method"}
    assert "Invoke" in client_methods
    assert [p["name"] for p in client_methods["Invoke"]["parameters"]] == ["operation", "payload"]
    assert "Close" in client_methods
    assert client_methods["Close"]["parameters"] == []

    top_funcs = {row["name"]: row for row in rows if row.get("type") is None and row.get("kind") == "function"}
    assert "NewClient" in top_funcs
    assert top_funcs["NewClient"]["parameters"] == []
