"""Tests for the gate that keeps crates/ish-core/schemas/host-callbacks.json in step with ish.h and the ABI."""

import copy
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "sdks/c/scripts"))

import check_host_callbacks  # noqa: E402

SPEC, HEADER, CATALOG = check_host_callbacks.load()


def errors(spec=None, header=None, catalog=None):
    return check_host_callbacks.check(spec or SPEC, header or HEADER, catalog or CATALOG)


def mutated(fn):
    spec = copy.deepcopy(SPEC)
    fn(spec)
    return errors(spec)


def test_checked_in_spec_is_valid():
    assert errors() == []


def test_new_callback_kind_in_the_header_must_get_a_convention():
    header = HEADER + "\ntypedef int32_t (*ish_brand_new_callback)(const char *request_json, void *user_data);\n"
    assert any("brand_new" in e for e in errors(header=header))


def test_unknown_entry_point_and_wrong_callback_kind_fail():
    assert any("ish_ffi_nope" in e for e in mutated(lambda s: s["entry_points"].update(ish_ffi_nope=copy.deepcopy(s["entry_points"]["ish_ffi_workflow_graph_run"]))))
    assert any("does not take" in e for e in mutated(lambda s: s["entry_points"]["ish_ffi_workflow_graph_run"].update(callback="model")))


def test_unsupported_schema_keyword_and_dangling_ref_fail():
    def keyword(s):
        s["entry_points"]["ish_ffi_workflow_graph_run"]["response_schema"]["patternProperties"] = {}

    assert any("patternProperties" in e for e in mutated(keyword))

    def dangling(s):
        s["entry_points"]["ish_ffi_workflow_graph_run"]["request_schema"]["properties"]["graph"] = {"$ref": "#/$defs/Missing"}

    assert any("Missing" in e for e in mutated(dangling))


def test_a_graph_runs_and_validates_by_handle_never_by_a_graph_member():
    def inline_graph(s):
        s["entry_points"]["ish_ffi_workflow_graph_run"]["request_schema"]["properties"]["graph"] = {"type": "object"}

    def no_handle(s):
        del s["entry_points"]["ish_ffi_workflow_graph_run"]["request_schema"]["properties"]["graph_handle"]

    assert any("runs a graph by handle" in e for e in mutated(inline_graph))
    assert any("runs a graph by handle" in e for e in mutated(no_handle))

    catalog = copy.deepcopy(CATALOG)
    catalog["operations"]["workflow.graph.validate"]["request_schema"]["properties"]["graph"] = {"type": "object"}
    assert any("validates a graph by handle" in e for e in errors(catalog=catalog))


def test_storage_dispatch_must_cover_every_request_op():
    def drop(s):
        del s["callbacks"]["storage"]["dispatch"]["delete"]

    assert any("delete" in e for e in mutated(drop))

    def drop_response(s):
        del s["callbacks"]["storage"]["response"]["by_op"]["scan"]

    assert any("by_op" in e for e in mutated(drop_response))


def test_scan_op_is_required_and_scan_mode_published():
    assert any("scan" in e for e in mutated(lambda s: s["callbacks"]["storage"]["dispatch"]["scan"].update(optional=True)))
    assert any("scan_mode" in e for e in mutated(lambda s: s["entry_points"]["ish_ffi_persistence_open_connector"]["request_schema"]["properties"].pop("scan_mode")))


def test_handler_call_operations_must_match_the_rust_host_operations():
    def drop(s):
        del s["entry_points"]["ish_ffi_call_with_handlers"]["operations"]["data_policy.engine.unmask"]

    assert any("host_ops.rs operations" in e for e in mutated(drop))

    def extra(s):
        entry = s["entry_points"]["ish_ffi_call_with_handlers"]
        entry["operations"]["data_policy.engine.invented"] = copy.deepcopy(entry["operations"]["data_policy.engine.unmask"])

    assert any("host_ops.rs operations" in e for e in mutated(extra))

    def enum(s):
        s["entry_points"]["ish_ffi_call_with_handlers"]["request_schema"]["properties"]["operation"]["enum"].pop()

    assert any("`operation` enum" in e for e in mutated(enum))


def test_handler_call_operation_must_name_catalog_request_and_rust_texts():
    def request_operation(s):
        s["entry_points"]["ish_ffi_call_with_handlers"]["operations"]["mcp.server.handle"]["request_operation"] = "no.such.op"

    assert any("is not a catalog operation" in e for e in mutated(request_operation))

    def field(s):
        s["entry_points"]["ish_ffi_call_with_handlers"]["operations"]["a2a.message.send"]["dispatch"]["registered_field"] = "nope"

    assert any("registered_field" in e for e in mutated(field))

    def text(s):
        s["entry_points"]["ish_ffi_call_with_handlers"]["operations"]["data_policy.engine.unmask"]["dispatch"]["missing_handler_error"] = "made up"

    assert any("not a text of the Rust core" in e for e in mutated(text))

    def result(s):
        s["entry_points"]["ish_ffi_call_with_handlers"]["operations"]["a2a.message.send"]["handler_result"] = {}

    assert any("handler_result" in e for e in mutated(result))


def test_side_effect_reserved_status_lookup_must_exist_in_rust_and_the_header():
    def rename(s):
        reserved = s["entry_points"]["ish_ffi_transactional_side_effect_run"]["dispatch"]["reserved_names"]
        reserved["__ish_invented"] = reserved.pop("__ish_status_lookup")

    assert any("__ish_invented" in e for e in mutated(rename))
    assert any("ish.h must document the reserved callback name __ish_status_lookup" in e
               for e in errors(header=HEADER.replace("__ish_status_lookup", "__ish_other")))

    def unquoted(s):
        reserved = s["entry_points"]["ish_ffi_transactional_side_effect_run"]["dispatch"]["reserved_names"]
        reserved["__ish_status_lookup"]["omitted_when_unregistered"] = "fails with 'A made up message'"

    assert any("omitted_when_unregistered" in e for e in mutated(unquoted))
