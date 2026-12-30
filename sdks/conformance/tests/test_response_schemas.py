"""Response-schema audit: what Rust returns must validate against the closed response schemas."""

import ctypes
import json
import os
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


def test_validator_checks_content_encoding_and_exclusive_bounds_and_ignores_annotations():
    encoded = {"type": "string", "contentEncoding": "base64"}
    assert audit.validate(encoded, "aGk=") == [] and audit.validate(encoded, "") == []
    assert any("contentEncoding" in e for e in audit.validate(encoded, "not base64!"))
    with pytest.raises(ValueError, match="unsupported contentEncoding"):
        audit.validate({"type": "string", "contentEncoding": "base32"}, "x")
    bounded = {"type": "number", "exclusiveMinimum": 0, "exclusiveMaximum": 10}
    assert audit.validate(bounded, 5) == []
    assert any("exclusiveMinimum" in e for e in audit.validate(bounded, 0))
    assert any("exclusiveMaximum" in e for e in audit.validate(bounded, 10))
    shorthand = {"type": "object", "properties": {"name": {"type": "string"}}, "x-ish-string-shorthand": "name"}
    assert audit.validate(shorthand, {"name": "n"}) == []
    with pytest.raises(ValueError, match="unsupported schema keywords"):
        audit.validate({"x-unknown": 1}, 1)


def test_every_response_schema_uses_only_keywords_the_validator_knows():
    for op, entry in CATALOG.items():
        stack = [entry["response_schema"]]
        while stack:
            node = stack.pop()
            if isinstance(node, dict):
                for key in ("properties", "$defs"):
                    stack.extend(node.get(key, {}).values())
                for key in ("items", "additionalProperties"):
                    if isinstance(node.get(key), dict):
                        stack.append(node[key])
                for key in ("oneOf", "anyOf", "allOf"):
                    stack.extend(node.get(key, []))
                assert set(node) <= audit.SUPPORTED, (op, sorted(set(node) - audit.SUPPORTED))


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
    path = Path(os.environ.get("ISH_NATIVE_LIBRARY") or ROOT / "target" / "release" / stem)
    if not path.exists():
        pytest.skip("build the native library first: cargo build --release -p ish-core (or set ISH_NATIVE_LIBRARY)")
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
    store = _call(lib, "persistence.create", {"mode": "memory"})["data"]["handle"]
    cases = [{"id": "a", "input": "i"}]
    scored = [{**case, "expected": {"expected_output_contains": "x"}} for case in cases]
    from_cases = _call(lib, "eval.suite", {"cases": [{"id": "a", "observed": {"output": "x"}, "expected": {"expected_output_contains": "x"}}]})
    assert _call(lib, "eval.run.prepare", {"handle": store, "run_id": "r1", "cases": cases})["ok"]
    captured = _call(lib, "eval.suite", {"cases": scored, "captures": [{"id": "a", "observed": {"output": "x"}}], "capture_artifact": True})
    saved = _call(lib, "eval.run.save_claimed", {"handle": store, "run_id": "r1", "artifact": captured["data"]["artifact"]})
    # a graph is built on a handle (create, add_node, add_edge) and validated by that handle
    graph = _call(lib, "workflow.graph.create", {"entry": "a"})["data"]["handle"]
    _call(lib, "workflow.graph.add_node", {"handle": graph, "name": "a", "handler": "h"})
    _call(lib, "workflow.graph.add_edge", {"handle": graph, "source": "a", "target": "END"})
    rows = [
        ("server.validate_bind", _call(lib, "server.validate_bind", {})),
        ("events.create", _call(lib, "events.create", {})),
        ("events.create", _call(lib, "events.create", {"grammar": "mqtt"})),
        ("eval.suite", from_cases),
        ("eval.suite", captured),
        ("eval.run.save_claimed", saved),
        ("workflow.graph.validate", _call(lib, "workflow.graph.validate", {"handle": graph})),
    ]
    assert all(envelope["ok"] for _, envelope in rows), rows
    violations, checked = audit.audit(rows, CATALOG)
    assert violations == {}
    assert set(checked) == {"server.validate_bind", "events.create", "eval.suite", "eval.run.save_claimed", "workflow.graph.validate"}


def test_stream_plan_otel_describe_and_execution_metadata_responses_validate():
    lib = _library()
    exporter = _call(lib, "otel.exporter.create", {"export_to_memory": True})["data"]["handle"]
    rows = [
        ("server.stream_plan", _call(lib, "server.stream_plan", {"format": "sse"})),
        ("server.stream_plan", _call(lib, "server.stream_plan", {"format": "ndjson"})),
        ("otel.exporter.describe", _call(lib, "otel.exporter.describe", {"handle": exporter})),
        ("tool.execution_metadata.normalize", _call(lib, "tool.execution_metadata.normalize", {"descriptor": {}})),
        ("tool.execution_metadata.normalize", _call(lib, "tool.execution_metadata.normalize", {"descriptor": {"parallel_safe": True}})),
    ]
    assert all(envelope["ok"] for _, envelope in rows), rows
    assert [rows[0][1]["data"]["connection"], rows[1][1]["data"]["connection"]] == ["close", "keep-alive"]
    assert rows[2][1]["data"]["export_timeout"] == 5.0
    # Rust omits a member that is unset (never a null): the unset one is absent, the given one is the value
    assert ["parallel_safe" in rows[3][1]["data"], rows[4][1]["data"]["parallel_safe"]] == [False, True]
    violations, checked = audit.audit(rows, CATALOG)
    assert violations == {}
    assert len(checked) == 3
    # mcp.transport.start answers what its transport's start answers, the effective page limit included.
    schema = CATALOG["mcp.transport.start"]["response_schema"]
    assert audit.validate(schema, {"handle": "mcp_client_1", "max_catalog_pages": 64, "transport": "stdio"}) == []
    assert audit.validate(schema, {"handle": "mcp_client_1", "transport": "stdio"})


def test_a_line_that_is_not_a_row_fails_the_check(tmp_path, monkeypatch):
    malformed = []
    rows = audit.parse_rows('abi.version\t{"ok": true, "data": {}}\n\nabi.version\t{"ok": tr\nno tab here\n~nochange:x\t{}\n', malformed)
    assert rows == [("abi.version", {"ok": True, "data": {}})]
    assert [line.split(":")[0] for line in malformed] == ["line 3", "line 4"]
    op = next(iter(CATALOG))
    trace = tmp_path / "trace"
    trace.write_text(f'{op}\t{{"ok": false, "error": {{}}}}\n{op}\t{{"ok": tru\n')
    monkeypatch.setattr(sys, "argv", ["check_response_schemas", str(trace)])
    assert audit.main() == 1
    trace.write_text(f'{op}\t{{"ok": false, "error": {{}}}}\n')
    assert audit.main() == 0


CODES = ["runner_closed", "stream_closed"]


def always_failing(tmp_path, monkeypatch, capsys, rows, marker=CODES, schema=None, require_all=True):
    """(exit code, what was said) of the check on a catalog of one operation that always fails."""
    catalog = {"x.fail": {"request_schema": {}, "response_schema": {"not": {}} if schema is None else schema}}
    if marker is not None:
        catalog["x.fail"]["always_fails"] = marker
    trace = tmp_path / "trace"
    trace.write_text("".join(f"x.fail\t{json.dumps(row)}\n" for row in rows))
    monkeypatch.setattr(audit, "load_catalog", lambda: catalog)
    monkeypatch.setattr(sys, "argv", ["check_response_schemas", str(trace), *(["--require-all"] if require_all else [])])
    return audit.main(), capsys.readouterr().err


def failed(*codes):
    return [{"ok": False, "error": "e", "code": code, "details": {}} for code in codes]


def test_an_operation_that_always_fails_passes_on_exactly_its_declared_codes(tmp_path, monkeypatch, capsys):
    run = lambda *args, **options: always_failing(tmp_path, monkeypatch, capsys, *args, **options)  # noqa: E731
    assert run(failed(*CODES)) == (0, "")
    for require_all in (True, False):
        code, said = run(failed(*CODES) + [{"ok": True, "data": {}}], require_all=require_all)
        assert code == 1 and "DRIFT x.fail" in said
    code, said = run(failed("runner_closed"))
    assert code == 1 and "never failed with its declared code 'stream_closed'" in said
    assert run(failed("runner_closed"), require_all=False) == (0, "")
    code, said = run(failed(*CODES, "handle_closed"))
    assert code == 1 and "failed with 'handle_closed', which always_fails does not declare" in said


def test_a_marker_names_known_codes_and_goes_with_the_unsatisfiable_schema(tmp_path, monkeypatch, capsys):
    run = lambda *args, **options: always_failing(tmp_path, monkeypatch, capsys, *args, **options)  # noqa: E731
    code, said = run(failed(*CODES, "no_such_code"), marker=[*CODES, "no_such_code"])
    assert code == 1 and "'no_such_code', which is not in error-codes.json" in said
    code, said = run(failed(*CODES), schema={"type": "object"})
    assert code == 1 and "belong together" in said
    code, said = run(failed(*CODES), marker=None)
    assert code == 1 and "belong together" in said
    code, said = run(failed(*CODES), marker=[])
    assert code == 1 and "must list its codes" in said


def test_only_the_state_report_always_fails():
    assert [op for op, entry in CATALOG.items() if "always_fails" in entry] == ["host.state.require"]


def test_a_name_the_response_type_does_not_declare_is_listed():
    types = {"R": {"fields": [{"key": "a", "type": {"k": "list", "of": {"k": "type", "name": "I"}}}, {"key": "open", "type": {"k": "json"}}]},
             "I": {"fields": [{"key": "b", "type": {"k": "string"}}]}}
    data = {"a": [{"b": "x", "c": 1}], "open": {"anything": 1}, "d": 2}
    assert sorted(audit.undeclared(types, {"k": "type", "name": "R"}, data, "op.x")) == ["op.x.a[].c", "op.x.d"]


def test_the_check_fails_on_an_undeclared_name(tmp_path, monkeypatch, capsys):
    op = "mcp.client.catalog"
    trace = tmp_path / "trace"
    trace.write_text(f'{op}\t{json.dumps({"ok": True, "data": {"items": []}})}\n')
    monkeypatch.setattr(sys, "argv", ["check_response_schemas", str(trace)])
    assert audit.main() == 0
    trace.write_text(f'{op}\t{json.dumps({"ok": True, "data": {"items": [], "surplus": 1}})}\n')
    monkeypatch.setattr(audit, "load_catalog", lambda: {op: {"request_schema": {}, "response_schema": {"type": "object"}}})
    assert audit.main() == 1
    assert f"UNDECLARED {op}.surplus" in capsys.readouterr().out


def test_names_the_schema_says_are_not_fixed_are_not_undeclared():
    types = {"R": {"fields": [{"key": "tool", "type": {"k": "type", "name": "T"}}]}, "T": {"fields": [{"key": "a", "type": {"k": "string"}}]}, "E": {"fields": []}}
    of = lambda name, data, schema: sorted(audit.undeclared(types, {"k": "type", "name": name}, data, "op.x", schema))  # noqa: E731
    data = {"tool": {"a": "x", "own": 1}}
    assert of("R", data, {"properties": {"tool": {"type": "object"}}}) == ["op.x.tool.own"]
    assert of("R", data, {"properties": {"tool": {"x-ish-free-form": "the caller's tool"}}}) == []
    assert of("E", {"caller_key": {}}, {"type": "object", "additionalProperties": {"type": "object"}}) == []
    assert of("E", {"caller_key": {}}, {"type": "object", "additionalProperties": True}) == ["op.x.caller_key"]
