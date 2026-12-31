import importlib.util
from pathlib import Path
import sys

import pytest

HERE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HERE))


def load(name):
    spec = importlib.util.spec_from_file_location(name, HERE / (name + ".py"))
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


def test_wrapper_source_scan_rejects_empty(tmp_path):
    gate = load("check_wrapper_only")
    with pytest.raises(ValueError, match="no SDK source"):
        gate.source_files("python", tmp_path)


def test_portable_scan_rejects_empty(tmp_path):
    gate = load("check_portable_abi_parity")
    with pytest.raises(ValueError, match="no SDK source"):
        list(gate.sdk_source(tmp_path))


def test_operation_scan_rejects_missing_root(tmp_path, monkeypatch):
    gate = load("check_operation_coverage")
    monkeypatch.setattr(gate, "ROOT", tmp_path)
    with pytest.raises(ValueError, match="no SDK source"):
        gate.read_sources("python")


def test_generated_scan_rejects_missing_root(tmp_path, monkeypatch):
    gate = load("generated_sdks")
    monkeypatch.setattr(gate, "ROOT", tmp_path)
    with pytest.raises(ValueError, match="no source files"):
        gate.spelled("python", set())


def test_glue_scan_rejects_missing_root(tmp_path, monkeypatch):
    path = HERE.parent / "generator/check_glue.py"
    spec = importlib.util.spec_from_file_location("check_glue_audit", path)
    module = importlib.util.module_from_spec(spec)
    sys.path.insert(0, str(path.parent))
    try:
        spec.loader.exec_module(module)
    finally:
        sys.path.pop(0)
    monkeypatch.setitem(module.SOURCES, "go", (tmp_path, ["*.go"]))
    with pytest.raises(ValueError, match="no SDK files"):
        module.files("go")


def test_design_rejects_empty_document(tmp_path):
    gate = load("check_design_surface")
    doc = tmp_path / "empty.md"
    doc.write_text("")
    with pytest.raises(ValueError, match="no judged design rows"):
        gate.main(["--doc", str(doc)])


@pytest.mark.parametrize("name", ["check_sdk_feature_parity", "check_sdk_signature_parity"])
def test_parity_rejects_empty_lock_model(name, monkeypatch):
    from types import SimpleNamespace
    gate = load(name)
    monkeypatch.setattr(gate.sm, "load_models", lambda *args: {sdk: SimpleNamespace(types={}) for sdk in gate.SDKS})
    with pytest.raises(ValueError, match="no types or members"):
        if name == "check_sdk_feature_parity":
            gate.main([])
        else:
            gate.run()


def test_response_schema_rejects_empty_trace(tmp_path, monkeypatch):
    gate = load("check_response_schemas")
    trace = tmp_path / "trace"
    trace.write_text("")
    monkeypatch.setattr(sys, "argv", ["check_response_schemas", str(trace)])
    with pytest.raises(ValueError, match="nonempty traces"):
        gate.main()


def test_inventory_rejects_no_sdk_models(monkeypatch):
    gate = load("public_api_inventory")
    monkeypatch.setattr(gate.sm, "load_models", lambda: {})
    with pytest.raises(ValueError, match="nonempty SDK locks"):
        gate.lock_inventory()


def test_ownership_rejects_empty_manifest(tmp_path, monkeypatch):
    gate = load("check_source_ownership")
    manifest = tmp_path / "manifest.json"
    manifest.write_text('{"operations": {}}')
    monkeypatch.setattr(gate, "MANIFEST", manifest)
    with pytest.raises(ValueError, match="nonempty operation manifest"):
        gate.main()


def test_coverage_rejects_empty_cases_and_operations(tmp_path):
    gate = load("check_conformance_coverage")
    import json
    conf = tmp_path / "sdks/conformance"
    conf.mkdir(parents=True)
    schemas = tmp_path / "crates/ish-core/schemas"
    schemas.mkdir(parents=True)
    (schemas / "error-codes.json").write_text('{"codes": {}}')
    for name, value in {
        "cases.json": {"cases": []},
        "capabilities.json": {"feature_inventory": []},
        "operation_exposure.json": {},
        "operation-conformance.json": {"operations": {}},
        "operation-differential.json": {},
        "public-api-surface.json": {"sdk_locks": {}},
    }.items():
        (conf / name).write_text(json.dumps(value))
    problems = gate.check(tmp_path)
    assert any("no cases" in p for p in problems)
    assert any("no operations" in p for p in problems)


def test_api_lock_rejects_empty_extraction(tmp_path, monkeypatch):
    path = HERE.parent / "generator/api_lock.py"
    spec = importlib.util.spec_from_file_location("api_lock_audit", path)
    gate = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = gate
    spec.loader.exec_module(gate)
    monkeypatch.setattr(gate, "LOCK_DIR", tmp_path)
    monkeypatch.setattr(gate, "extract", lambda lang: [])
    with pytest.raises(ValueError, match="no public declarations"):
        gate.main(["--lang", "python"])


def test_rust_inventory_rejects_an_empty_rustdoc_folder(tmp_path, monkeypatch):
    gate = load("rust_public_api_inventory")
    written = []
    monkeypatch.setattr(gate, "DOCS", tmp_path)
    monkeypatch.setattr(gate, "write_outputs", lambda *args, **kwargs: written.append(args))
    with pytest.raises(ValueError, match="no public Rust declarations"):
        gate.generate()
    assert written == []


def test_rust_inventory_check_rejects_an_empty_surface(tmp_path, monkeypatch):
    gate = load("rust_public_api_inventory")
    surface = tmp_path / "rust-public-api-surface.json"
    surface.write_text('{"items": [], "surface_fingerprint": ""}')
    monkeypatch.setattr(gate, "OUTPUT", surface)
    monkeypatch.setattr(gate, "context", lambda: ({}, {}, set(), set()))
    with pytest.raises(ValueError, match="lists no public Rust declarations"):
        gate.check()
