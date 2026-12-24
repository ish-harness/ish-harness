"""Tests for the gate that requires every ABI operation to publish request/response schemas."""

import copy
import json
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "sdks/c/scripts"))

import check_abi_manifest  # noqa: E402

SOURCE = (
    check_abi_manifest.RUST_SOURCE.read_text(encoding="utf-8")
    + "\n"
    + check_abi_manifest.C_API_SOURCE.read_text(encoding="utf-8")
)
MANIFEST = check_abi_manifest.expected_manifest(SOURCE)
CATALOG = json.loads(check_abi_manifest.SCHEMAS.read_text(encoding="utf-8"))


def use_catalog(monkeypatch, tmp_path, catalog):
    path = tmp_path / "operation-schemas.json"
    path.write_text(json.dumps(catalog), encoding="utf-8")
    monkeypatch.setattr(check_abi_manifest, "SCHEMAS", path)


def test_catalog_covers_every_manifest_operation():
    assert sorted(CATALOG["operations"]) == MANIFEST["operations"]
    assert CATALOG["covered_operation_count"] == MANIFEST["operation_count"]
    assert CATALOG["coverage"] == "complete"
    check_abi_manifest.check_payload_schemas(SOURCE, MANIFEST)


def test_new_operation_without_schema_fails(monkeypatch):
    manifest = copy.deepcopy(MANIFEST)
    manifest["operations"] = sorted(manifest["operations"] + ["zz.new_operation"])
    manifest["operation_count"] += 1
    with pytest.raises(ValueError, match=r"zz\.new_operation"):
        check_abi_manifest.check_payload_schemas(SOURCE, manifest)


def test_removed_schema_fails(monkeypatch, tmp_path):
    catalog = copy.deepcopy(CATALOG)
    del catalog["operations"]["bm25.tokenize"]
    catalog["covered_operation_count"] -= 1
    use_catalog(monkeypatch, tmp_path, catalog)
    with pytest.raises(ValueError, match=r"bm25\.tokenize"):
        check_abi_manifest.check_payload_schemas(SOURCE, MANIFEST)


def test_partial_coverage_marker_fails(monkeypatch, tmp_path):
    catalog = copy.deepcopy(CATALOG)
    catalog["coverage"] = "partial"
    use_catalog(monkeypatch, tmp_path, catalog)
    with pytest.raises(ValueError, match="complete"):
        check_abi_manifest.check_payload_schemas(SOURCE, MANIFEST)


def test_request_schema_missing_a_handler_field_fails(monkeypatch, tmp_path):
    catalog = copy.deepcopy(CATALOG)
    del catalog["operations"]["bm25.add"]["request_schema"]["properties"]["text"]
    catalog["operations"]["bm25.add"]["request_schema"]["required"] = ["handle"]
    use_catalog(monkeypatch, tmp_path, catalog)
    with pytest.raises(ValueError, match="misses Rust fields"):
        check_abi_manifest.check_payload_schemas(SOURCE, MANIFEST)


def test_request_schema_must_accept_objects(monkeypatch, tmp_path):
    catalog = copy.deepcopy(CATALOG)
    catalog["operations"]["bm25.add"]["request_schema"]["type"] = "array"
    use_catalog(monkeypatch, tmp_path, catalog)
    with pytest.raises(ValueError, match="accept a JSON object"):
        check_abi_manifest.check_payload_schemas(SOURCE, MANIFEST)


def test_integral_float_in_catalog_fails(monkeypatch, tmp_path):
    catalog = copy.deepcopy(CATALOG)
    catalog["operations"]["bm25.create"]["request_schema"]["properties"]["k1"]["default"] = 2.0
    use_catalog(monkeypatch, tmp_path, catalog)
    with pytest.raises(ValueError, match="integers"):
        check_abi_manifest.check_payload_schemas(SOURCE, MANIFEST)


def test_only_a_marked_operation_may_have_the_response_schema_nothing_satisfies(monkeypatch, tmp_path):
    never = CATALOG["operations"]["host.state.require"]["response_schema"]
    assert never == check_abi_manifest.never_succeeds_schema(CATALOG["schema_dialect"])
    unmarked = copy.deepcopy(CATALOG)
    del unmarked["operations"]["host.state.require"]["always_fails"]
    other = copy.deepcopy(CATALOG)
    other["operations"]["bm25.add"]["response_schema"] = never
    for catalog, operation in ((unmarked, "host.state.require"), (other, "bm25.add")):
        use_catalog(monkeypatch, tmp_path, catalog)
        with pytest.raises(ValueError, match=rf"{operation}.response_schema uses keywords unsupported.*'not'"):
            check_abi_manifest.check_payload_schemas(SOURCE, MANIFEST)


@pytest.mark.parametrize("schema", [{"type": "object"}, {}, {"not": {"type": "string"}}, {"not": {}, "type": "object"}])
def test_a_marked_operation_may_have_no_other_response_schema(monkeypatch, tmp_path, schema):
    catalog = copy.deepcopy(CATALOG)
    catalog["operations"]["host.state.require"]["response_schema"] = {"$schema": CATALOG["schema_dialect"], **schema}
    use_catalog(monkeypatch, tmp_path, catalog)
    with pytest.raises(ValueError, match="host.state.require is marked always_fails"):
        check_abi_manifest.check_payload_schemas(SOURCE, MANIFEST)
