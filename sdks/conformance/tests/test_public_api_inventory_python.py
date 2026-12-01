"""Regression tests for SDK-owned Python API declaration extraction."""

import importlib.util
from pathlib import Path


ROOT = Path(__file__).resolve().parents[3]
INVENTORY_PATH = ROOT / "sdks/conformance/public_api_inventory.py"
SPEC = importlib.util.spec_from_file_location("public_api_inventory_python", INVENTORY_PATH)
assert SPEC is not None and SPEC.loader is not None
inventory = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(inventory)


def test_python_surface_excludes_inherited_runtime_methods_but_keeps_sdk_methods() -> None:
    rows = inventory.python_surface()

    entity_type = next(
        row for row in rows
        if row.get("module") == "ish.primitives.types" and row.get("type") == "EntityType"
    )
    assert "upper" not in {member["name"] for member in entity_type["members"]}

    tool_set = next(
        row for row in rows
        if row.get("module") == "ish.integrations.protocols.mcp"
        and row.get("type") == "MCPToolSet"
    )
    tool_set_members = {member["name"] for member in tool_set["members"]}
    assert "close" in tool_set_members
    assert "append" not in tool_set_members

    native_runner = next(
        row for row in rows if row.get("type") == "NativeRunner"
    )
    assert {"run_sync", "stream_sync"}.issubset(
        {member["name"] for member in native_runner["members"]}
    )
