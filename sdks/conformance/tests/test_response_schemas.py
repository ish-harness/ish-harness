"""Response-schema audit: what Rust returns must validate against the closed response schemas."""

import ctypes
import json
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "sdks/conformance"))

import check_response_schemas as audit  # noqa: E402

CATALOG = audit.load_catalog()


def test_validator_enforces_closed_objects_required_members_and_types():
    schema = {"type": "object", "required": ["a"], "properties": {"a": {"type": "integer", "minimum": 1}, "b": {"type": ["string", "null"]}}, "additionalProperties": False}
    assert audit.validate(schema, {"a": 1, "b": None}) == []
    assert any("not in the closed schema" in e for e in audit.validate(schema, {"a": 1, "c": 2}))
    assert any("missing required" in e for e in audit.validate(schema, {}))
    assert any("expected integer" in e for e in audit.validate(schema, {"a": "x"}))
    assert any("minimum" in e for e in audit.validate(schema, {"a": 0}))
    assert any("expected integer" in e for e in audit.validate(schema, {"a": True}))


def test_validator_handles_refs_one_of_and_any_of():
    schema = {"$defs": {"N": {"type": "object", "required": ["k"], "properties": {"k": {"const": 1}}, "additionalProperties": False}},
              "oneOf": [{"$ref": "#/$defs/N"}, {"type": "string"}]}
    assert audit.validate(schema, {"k": 1}) == [] and audit.validate(schema, "s") == []
    assert audit.validate(schema, {"k": 2})
    assert audit.validate({"anyOf": [{"type": "string"}, {"type": "string", "minLength": 0}]}, "s") == []
    assert audit.validate({"oneOf": [{"type": "string"}, {"type": "string"}]}, "s")


def test_audit_reports_drift_and_ignores_error_envelopes():
    rows = [
        ("server.validate_bind", {"ok": True, "data": {"allowed": True, "request_timeout_seconds": 15, "max_body_bytes": 1048576, "surprise": 1}}),
        ("server.validate_bind", {"ok": False, "error": "nope"}),
        ("unknown.op", {"ok": True, "data": {}}),
    ]
    violations, checked = audit.audit(rows, CATALOG)
    assert checked == {"server.validate_bind": 1}
    assert any("surprise" in m for m in violations["server.validate_bind"])
    assert not any("max_body_bytes" in m for m in violations["server.validate_bind"])


def _library():
    suffix = {"darwin": "dylib", "win32": "dll"}.get(sys.platform, "so")
    stem = "ish_core.dll" if suffix == "dll" else f"libish_core.{suffix}"
    path = ROOT / "target" / "release" / stem
    if not path.exists():
        pytest.skip("build the native library first: cargo build --release -p ish-core")
    lib = ctypes.CDLL(str(path))
    lib.ish_ffi_call.restype = ctypes.c_void_p
    lib.ish_ffi_call.argtypes = [ctypes.c_char_p, ctypes.c_char_p]
    lib.ish_ffi_free.argtypes = [ctypes.c_void_p]
    return lib


def _call(lib, op, payload):
    raw = lib.ish_ffi_call(op.encode(), json.dumps(payload).encode())
    text = ctypes.string_at(raw).decode()
    lib.ish_ffi_free(raw)
    return json.loads(text)


def test_real_responses_for_previously_drifting_operations_validate():
    lib = _library()
    store = _call(lib, "persistence.create", {"mode": "Memory"})["data"]["handle"]
    cases = [{"id": "a", "input": "i", "expected_output_contains": "x"}]
    from_cases = _call(lib, "eval.suite", {"cases": [{"id": "a", "observed": {"output": "x"}, "expected": {"output_contains": "x"}}]})
    _call(lib, "eval.run.prepare", {"handle": store, "run_id": "r1", "cases": cases})
    captured = _call(lib, "eval.suite", {"cases": cases, "captures": [{"id": "a", "observed": {"output": "x"}}], "capture_artifact": True})
    saved = _call(lib, "eval.run.save_claimed", {"handle": store, "run_id": "r1", "artifact_json": json.dumps(captured["data"]["artifact"])})
    graph = {"entry": "a", "nodes": [{"id": "a", "handler": "h"}], "edges": {"a": ["END"]}}
    rows = [
        ("server.validate_bind", _call(lib, "server.validate_bind", {})),
        ("events.create", _call(lib, "events.create", {})),
        ("events.create", _call(lib, "events.create", {"grammar": "mqtt"})),
        ("eval.suite", from_cases),
        ("eval.suite", captured),
        ("eval.run.save_claimed", saved),
        ("workflow.graph.validate", _call(lib, "workflow.graph.validate", {"graph": graph})),
    ]
    assert all(envelope["ok"] for _, envelope in rows), rows
    violations, checked = audit.audit(rows, CATALOG)
    assert violations == {}
    assert set(checked) == {"server.validate_bind", "events.create", "eval.suite", "eval.run.save_claimed", "workflow.graph.validate"}
