"""Tests for the gate that keeps sdks/c/abi/facades.json (version 2) in step with the ABI and the design checklist."""

import copy
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "sdks/c/scripts"))

import check_facades  # noqa: E402

SPEC, OPS, SCHEMAS, ENTRIES = check_facades.load()
SCHEMA_OPS = sorted(SCHEMAS)  # the manifest is generated from the schemas; test against the schemas' own list


def errors(spec=None, ops=None, schemas=None):
    return check_facades.check_facades(spec or SPEC, ops or SCHEMA_OPS, schemas or SCHEMAS, ENTRIES)


def mutated(fn):
    spec = copy.deepcopy(SPEC)
    fn(spec)
    return errors(spec)


def method(spec, cls, name):
    return next(m for m in spec["classes"][cls]["methods"] if m["name"] == name)


def test_checked_in_spec_is_valid():
    assert errors() == []


def test_new_operation_under_a_class_prefix_must_be_decided():
    schemas = copy.deepcopy(SCHEMAS)
    schemas["sandbox.brand_new"] = copy.deepcopy(schemas["sandbox.create"])
    found = errors(ops=sorted(schemas), schemas=schemas)
    assert any("sandbox.brand_new" in e for e in found)


def test_removed_operation_fails():
    ops = [o for o in SCHEMA_OPS if o != "sandbox.read_file"]
    schemas = {k: v for k, v in SCHEMAS.items() if k != "sandbox.read_file"}
    assert any("sandbox.read_file" in e for e in errors(ops=ops, schemas=schemas))


def test_two_public_homes_for_one_operation_fail():
    def add(spec):
        spec["classes"]["Memory"]["methods"].append({"name": "again", "op": method(spec, "Sandbox", "read_file")["op"]})

    assert any("one place per operation" in e for e in mutated(add))


def test_get_prefix_and_reserved_names_fail():
    assert any("get_" in e for e in mutated(lambda s: method(s, "Sandbox", "read_file").update(name="get_file")))


def test_static_class_holds_no_handle():
    assert any("static" in e for e in mutated(lambda s: s["classes"]["Security"].update(handle_kind="sandbox")))


def test_cancellation_must_come_first():
    def reorder(spec):
        hm = spec["host_members"]
        spec["host_members"] = {**{k: v for k, v in hm.items() if k != "cancellation"}, "cancellation": hm["cancellation"]}

    assert any("cancellation must come first" in e for e in mutated(reorder))


def test_a_missing_top_level_name_fails_the_count():
    count = check_facades.PUBLIC_TOP_LEVEL_COUNT
    wanted = f"the public top level has {count - 1} names, the design fixes {count}"
    assert any(wanted in e for e in mutated(lambda s: s["classes"].pop("Web")))


def test_excluded_without_reason_fails():
    def strip(spec):
        c = next(c for c in spec["classes"].values() if c.get("excluded"))
        op = next(iter(c["excluded"]))
        c["excluded"][op] = ""

    assert any("needs a reason" in e for e in mutated(strip))


def test_bad_creator_or_close_fails():
    def bad(spec):
        spec["handle_kinds"]["sandbox"]["close"] = "nope.close"

    assert any("nope.close" in e for e in mutated(bad))


def test_unknown_function_kind_fails():
    def bad(spec):
        spec["host_members"]["engine"]["kind"] = "lambda"

    assert any("engine" in e for e in mutated(bad))
