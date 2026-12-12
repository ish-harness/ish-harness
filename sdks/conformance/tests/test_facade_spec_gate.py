"""Tests for the gate that keeps sdks/c/abi/facades.json in step with the ABI."""

import copy
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "sdks/c/scripts"))

import check_facades  # noqa: E402

SPEC, OPS, SCHEMAS, ENTRIES = check_facades.load()


def errors(spec=None, ops=None, schemas=None):
    return check_facades.check_facades(spec or SPEC, ops or OPS, schemas or SCHEMAS, ENTRIES)


def mutated(fn):
    spec = copy.deepcopy(SPEC)
    fn(spec)
    return errors(spec)


def method(spec, cls, name):
    return next(m for m in spec["facades"][cls]["methods"] if m["name"] == name)


def test_checked_in_spec_is_valid():
    assert errors() == []


def test_new_operation_under_a_facade_prefix_must_be_decided():
    found = errors(ops=sorted(OPS + ["sandbox.brand_new"]))
    assert any("sandbox.brand_new" in e for e in found)


def test_removed_operation_fails():
    ops = [o for o in OPS if o != "sandbox.read_file"]
    assert any("sandbox.read_file" in e and "does not exist" in e for e in errors(ops=ops))


def test_unknown_result_field_fails():
    found = mutated(lambda s: method(s, "Sandbox", "read_file").update(result="nope"))
    assert any("nope" in e for e in found)


def test_unknown_fixed_field_and_bad_enum_fail():
    found = mutated(lambda s: method(s, "PersistenceStore", "diagnostics").update(fixed={"zzz": "x"}))
    assert any("zzz" in e for e in found)
    found = mutated(lambda s: method(s, "PersistenceStore", "diagnostics").update(fixed={"action": "bogus"}))
    assert any("bogus" in e for e in found)


def test_duplicate_method_name_fails():
    def edit(s):
        method(s, "Sandbox", "grep")["name"] = "glob"

    assert any("duplicate method name" in e for e in mutated(edit))


def test_method_that_is_also_excluded_fails():
    def edit(s):
        s["facades"]["Sandbox"]["excluded"]["sandbox.read_file"] = "listed twice on purpose for the test"

    assert any("both a method and excluded" in e for e in mutated(edit))


def test_excluded_without_reason_fails():
    def edit(s):
        s["facades"]["Sandbox"]["excluded"]["sandbox.tools"] = ""

    assert any("needs a reason" in e for e in mutated(edit))


def test_bad_close_or_creator_fails():
    def edit(s):
        s["handle_kinds"]["permissions"]["close"] = "permissions.nope"
        s["handle_kinds"]["sandbox"]["creator"] = "sandbox.read_file"

    found = mutated(edit)
    assert any("permissions.nope" in e for e in found)
    assert any("no 'handle' field" in e for e in found)


def test_wrong_handle_kind_fails():
    def edit(s):
        s["facades"]["Sandbox"]["handle_kind"] = "bogus"

    assert any("unknown handle kind" in e for e in mutated(edit))


def test_method_outside_owned_prefix_takes_handle_fails():
    def edit(s):
        s["facades"]["Sandbox"]["methods"].append({"name": "flush", "op": "persistence.flush", "result": None})

    assert any("outside owned prefix" in e for e in mutated(edit))


def test_constructor_handle_field_must_exist():
    def edit(s):
        s["facades"]["ContextStore"]["constructor_handle_fields"] = {"nope": "persistence"}

    assert any("nope" in e for e in mutated(edit))


def test_uses_handle_must_name_an_owned_kind_on_a_handleless_facade():
    found = mutated(lambda s: s["facades"]["DurableWorkflow"]["uses_handle"].update(kind="nope"))
    assert any("unknown handle kind 'nope'" in e for e in found)
    found = mutated(lambda s: s["facades"]["BoundedMailbox"].update(uses_handle={"kind": "persistence", "create": True}))
    assert any("no handle kind of their own" in e for e in found)


def test_constructor_field_must_be_a_request_field_and_not_the_handle():
    found = mutated(lambda s: s["facades"]["RemoteAgent"]["constructor_fields"].append("nope"))
    assert any("constructor field 'nope'" in e for e in found)
    found = mutated(lambda s: s["facades"]["DurableWorkflow"]["constructor_fields"].append("handle"))
    assert any("handle field cannot be a constructor field" in e for e in found)


def test_callback_method_needs_a_real_entry_point():
    found = mutated(lambda s: s["facades"]["DurableWorkflow"]["callback_methods"][0].update(entry="ish_ffi_nope"))
    assert any("ish_ffi_nope" in e for e in found)


def test_graph_validate_must_name_the_graph_validate_operation():
    found = mutated(lambda s: s["facades"]["DurableWorkflow"]["graph"].update(validate="workflow.approve"))
    assert any("graph validate" in e for e in found)
