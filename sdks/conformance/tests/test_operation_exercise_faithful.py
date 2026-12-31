"""The cross-SDK request comparison keeps every distinction Rust makes: it normalizes only where the request schema (or Rust's
own answer) makes two spellings one request."""

import json
import sys
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HERE))

import operation_exercise as ox  # noqa: E402

needs_rust = pytest.mark.skipif(ox.native_library() is None, reason="build ish-core (cargo build --release -p ish-core) or set ISH_NATIVE_LIBRARY")


def same(op, a, b):
    return ox.shape(json.dumps(a), op) == ox.shape(json.dumps(b), op)


def test_empty_allowlist_differs_from_an_absent_one():
    child = {"name": "child"}
    assert not same("agent.run", {"subagents": [{**child, "tools": []}]}, {"subagents": [child]})
    assert not same("agent.run", {"subagents": [{**child, "tools": []}]}, {"subagents": [{**child, "tools": ["x"]}]})
    assert same("agent.run", {"subagents": [{**child, "tools": []}]}, {"subagents": [{**child, "tools": []}]})


def test_null_message_content_is_content_left_out_and_nothing_else_is():
    calls = {"role": "assistant", "tool_calls": [{"id": "c", "name": "read", "arguments": {}}]}
    assert same("agent.run", {"history": [{**calls, "content": None}]}, {"history": [calls]})
    assert not same("agent.run", {"history": [{**calls, "content": []}]}, {"history": [calls]})
    assert not same("agent.run", {"history": [{**calls, "name": None}]}, {"history": [calls]})


def test_the_times_of_a_run_are_its_own_and_its_tokens_are_compared():
    def run(**own):
        return {"run": {"content": "a", "duration_ms": 1.5, "total_tokens": 5, "model_usages": [{"latency_ms": 2.5}], **own}}
    assert same("trace.trajectory", run(), run(duration_ms=9.5, model_usages=[{"latency_ms": 7.5}]))
    assert not same("trace.trajectory", run(), run(total_tokens=6))


def test_any_json_values_keep_nulls_and_empty_containers():
    base = {"model_config": {"a": None, "b": [], "c": {}, "d": [None, {}]}}
    assert same("agent.run", base, {"model_config": {"d": [None, {}], "c": {}, "b": [], "a": None}})
    for broken in ({"a": None, "b": [], "c": {}, "d": [None]}, {"b": [], "c": {}, "d": [None, {}]}, {"a": None, "c": {}, "d": [None, {}]},
                   {"a": None, "b": [], "d": [None, {}]}):
        assert not same("agent.run", base, {"model_config": broken})


def test_a_plain_member_at_its_zero_is_still_absent():
    assert same("agent.run", {"name": "a", "model": ""}, {"name": "a"})
    assert not same("agent.run", {"name": "a", "sovereign": False}, {"name": "a"})  # a run switches off what the agent has on
    assert not same("agent.run", {"name": "a", "max_turns": 0}, {"name": "a"})  # an optional member's zero is a value


def test_extra_folds_beside_members_but_a_collision_is_refused():
    assert same("agent.run", {"name": "a", "extra": {"zzz": 1}}, {"name": "a", "zzz": 1})
    supplied = ox.shape(json.dumps({"name": "a", "extra": {"name": "b"}}), "agent.run")
    assert ox.INVALID in supplied
    assert supplied != ox.shape(json.dumps({"name": "b"}), "agent.run")
    assert supplied != ox.shape(json.dumps({"name": "a"}), "agent.run")
    declared = ox.shape(json.dumps({"extra": {"max_turns": 3}}), "agent.run")  # declared, not supplied
    assert ox.INVALID in declared and declared != ox.shape(json.dumps({"max_turns": 3}), "agent.run")
    assert ox.INVALID in ox.shape(json.dumps({"name": "a", "extra": "x"}), "agent.run")
    traces = {("c", "go"): [("agent.run", '{"name":"a","extra":{"name":"b"}}')], ("c", "rust"): [("agent.run", '{"name":"b"}')]}
    assert ox.differential_errors(traces)
    assert same("agent.run", {"name": "a", "extra": None}, {"name": "a"})


def test_a_collision_inside_a_nested_typed_member_is_refused():
    nested = ox.shape(json.dumps({"subagents": [{"name": "c", "extra": {"name": "d"}}]}), "agent.run")
    assert ox.INVALID in nested


@needs_rust
def test_layers_are_merged_as_the_entry_reads_them():
    first = {"model": "first", "max_turns": 5}
    # a null member is unset, and Rust leaves it out at the entry: it replaces nothing
    assert same("agent.request.layer", {"layers": [first, {"model": None, "max_turns": None}]}, {"layers": [first]})
    # a member the request does not declare is kept as written, and the zero of a member that is not plain is a value
    assert not same("agent.request.layer", {"layers": [{"temperature": 0.5}, {"temperature": None}]}, {"layers": [{"temperature": 0.5}]})
    assert not same("agent.request.layer", {"layers": [first, {"max_turns": 0}]}, {"layers": [first]})
    assert same("agent.request.layer", {"layers": [{"name": "a"}, {"instructions": "i"}]}, {"layers": [{"name": "a", "instructions": "i"}]})
    assert same("agent.request.layer", {"layers": [None, {"name": "a"}]}, {"layers": [{"name": "a"}]})
    assert not same("agent.request.layer", {"layers": [{"name": "a"}, {"name": "b"}]}, {"layers": [{"name": "a"}]})


@needs_rust
def test_layers_that_rust_refuses_stay_refused():
    bad = ox.shape(json.dumps({"layers": [{"name": "a"}, 3]}), "agent.request.layer")
    assert ox.INVALID in bad
    assert bad != ox.shape(json.dumps({"layers": [{"name": "a"}]}), "agent.request.layer")
    assert ox.INVALID in ox.shape(json.dumps({"layers": "x"}), "agent.request.layer")


@needs_rust
def test_layered_empty_allowlist_survives():
    with_empty = {"layers": [{"subagents": [{"name": "child", "tools": []}]}]}
    without = {"layers": [{"subagents": [{"name": "child"}]}]}
    assert not same("agent.request.layer", with_empty, without)


def primitive(name, descriptor, **members):
    return {"kind": "tool", "name": name, "descriptor": descriptor, **members}


def compose(*primitives, tools=()):
    members = [{"member": "tools", "primitives": list(primitives)}] if primitives else []
    return {"request": {"tools": list(tools)}, "host": {"layers": [{"members": members}]}}


@needs_rust
def test_primitive_name_overwrites_the_descriptor_name_and_order_is_kept():
    alpha_beta = compose(primitive("alpha", {"name": "same"}), primitive("beta", {"name": "same"}))
    both_alpha = compose(primitive("alpha", {"name": "same"}), primitive("alpha", {"name": "same"}))
    assert not same("agent.request.compose", alpha_beta, both_alpha)
    named = compose(primitive("alpha", {"name": "same"}), primitive("beta", {"name": "same"}))
    plain = compose(primitive("alpha", {}), primitive("beta", {}))
    assert same("agent.request.compose", named, plain)  # Rust writes the primitive's name over the descriptor's
    assert not same("agent.request.compose", compose(primitive("alpha", {}), primitive("beta", {})),
                    compose(primitive("beta", {}), primitive("alpha", {})))  # appended in order, never sorted
    assert not same("agent.request.compose", compose(primitive("alpha", {})), compose(primitive("alpha", {}), primitive("beta", {})))


@needs_rust
def test_parameters_is_a_string_and_schema_is_json():
    string_form = compose(primitive("alpha", {"parameters": "city: string"}))
    schema_form = compose(primitive("alpha", {"schema": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}}))
    assert same("agent.request.compose", string_form, schema_form)  # Rust expands the short form into the schema
    object_params = ox.shape(json.dumps(compose(primitive("alpha", {"parameters": {"type": "object"}}))), "agent.request.compose")
    assert ox.INVALID not in object_params  # Rust accepts the JSON object under `parameters` as the schema, only if it does
    different = compose(primitive("alpha", {"parameters": "city: integer"}))
    assert not same("agent.request.compose", string_form, different)


@needs_rust
def test_a_tool_listed_in_request_or_as_primitive_is_one_tool_but_an_executor_is_a_fact():
    listed = compose(tools=[{"name": "alpha", "parameters": "a: string"}])
    lifted = compose(primitive("alpha", {"parameters": "a: string"}))
    assert not same("agent.request.compose", listed, lifted)  # a primitive tool is one the host registers (executors differ)
    with_executor = compose(primitive("alpha", {"parameters": "a: string"}, has_executor=True))
    assert not same("agent.request.compose", lifted, with_executor)


@needs_rust
def test_refusals_of_compose_are_compared():
    nameless = compose({"kind": "tool", "descriptor": {"name": "x"}})
    assert ox.INVALID in ox.shape(json.dumps(nameless), "agent.request.compose")
    assert not same("agent.request.compose", nameless, compose(primitive("x", {})))


def layered(*layers):
    return {"request": {}, "host": {"layers": [{"members": [{"member": "tools", "primitives": [primitive(n, {"name": "same"}) for n in names]}]} for names in layers]}}


@needs_rust
def test_the_same_primitives_in_a_different_layer_or_position_differ():
    assert not same("agent.request.compose", layered(["alpha"], ["beta"]), layered(["beta"], ["alpha"]))  # position
    assert not same("agent.request.compose", layered(["alpha"], []), layered([], ["alpha"]))  # layer index is Rust's answer
    assert not same("agent.request.compose", layered(["alpha", "beta"]), layered(["alpha"], ["beta"]))
    assert same("agent.request.compose", layered(["alpha"], ["beta"]), layered(["alpha"], ["beta"]))


@needs_rust
def test_null_layers_and_null_members_are_rust_answers():
    base = {"request": {}, "host": {"layers": [{"members": [{"member": "tools", "primitives": [primitive("alpha", {})]}]}]}}
    null_layer = {"request": {}, "host": {"layers": [None, *base["host"]["layers"]]}}
    null_members = {"request": {}, "host": {"layers": [{"members": None}, *base["host"]["layers"]]}}
    for variant in (null_layer, null_members):
        shaped = ox.shape(json.dumps(variant), "agent.request.compose")
        assert shaped != ox.shape(json.dumps(base), "agent.request.compose")


@needs_rust
def test_a_handle_of_the_sdk_process_is_planned_with_a_stand_in():
    def request(handle, **tool):
        return {"request": {"context_handle": handle}, "host": {"layers": [{"members": [
            {"member": "tools", "primitives": [primitive("alpha", tool)]}]}]}}

    one, other = "context_0000aaaa", "context_1111bbbb"
    # Rust answers both, so the zero-valued spellings it treats as absent are one request
    assert same("agent.request.compose", request(one, parameters="", raw_handles=False), request(other))
    assert ox.NOT_PLANNED_HERE not in ox.shape(json.dumps(request(one)), "agent.request.compose")
    assert not same("agent.request.compose", request(one, raw_handles=True), request(other))
    assert not same("agent.request.compose", request(one, parameters="a: string"), request(other))


def test_a_null_the_case_states_is_the_callers_and_any_other_is_an_sdks():
    history = lambda content: {"history": [{"role": "assistant", "content": content}]}
    cases = [{"id": "c", "operation_sequence": [{"operation": "agent.run", "payload": history(None)}]}]
    sent = [("agent.run", json.dumps(history(None)))]
    assert ox.null_member_errors({("c", "python"): sent}, cases) == []
    assert ox.null_member_errors({("d", "python"): sent}, cases)  # another case's null allows nothing here
    named = {"history": [{"role": "assistant", "content": None, "name": None}]}
    errors = ox.null_member_errors({("c", "go"): [("agent.run", json.dumps(named))]}, cases)
    assert len(errors) == 1 and "/history/0/name" in errors[0] and "content" not in errors[0]


def _closes(handles, *, released=()):
    return [("handle.close", json.dumps({"handle": h})) for h in handles] + [("handle.release", json.dumps({"handle": h})) for h in released]


def test_an_explicit_close_replaced_by_a_release_is_reported():
    traces = {("case", "python"): _closes(["wal_1", "ctx_1"]), ("case", "rust"): _closes(["wal_1"], released=["ctx_1"])}
    counts = ox.request_differences(traces)["counts"]
    assert counts == ["case/handle.close: calls per SDK {'python': 2, 'rust': 1}"]


def test_an_sdk_that_only_releases_is_compared_with_the_ones_that_close():
    traces = {("case", "python"): _closes(["wal_1"]), ("case", "go"): _closes([], released=["wal_1"])}
    assert ox.request_differences(traces)["counts"] == ["case/handle.close: calls per SDK {'go': 0, 'python': 1}"]


def test_releases_from_a_collector_are_not_counted():
    traces = {("case", "python"): _closes(["wal_1"], released=["ctx_1"]), ("case", "java"): _closes(["wal_1"])}
    assert ox.request_differences(traces) == {"keys": [], "values": [], "counts": [], "polls": []}


def test_a_session_job_id_is_masked_but_other_values_like_it_are_not():
    # a session's job ids are `<8 hex>-<n>`, new in every run; the same text elsewhere is data
    assert ox.shape('{"handle":"h","job_id":"f9ce0eff-1"}') == ox.shape('{"handle":"h","job_id":"4bf227fa-12"}')
    assert ox.shape('{"handle":"h","job_id":"9fade5b75f0a476a-1"}') == ox.shape('{"handle":"h","job_id":"3b0513440d61438e-1"}')
    assert ox.shape('{"handle":"h","job_id":"nightly-1"}') != ox.shape('{"handle":"h","job_id":"weekly-1"}')
    assert ox.shape('{"name":"f9ce0eff-1"}') != ox.shape('{"name":"4bf227fa-1"}')
