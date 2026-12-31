"""The signature scanners of `sdks/generator/check_member_optionality.py` read the forms the generated sources use, and a parameter they
cannot read is a finding (never a crash or a skip)."""

import sys
from pathlib import Path

GENERATOR = Path(__file__).resolve().parents[2] / "generator"
sys.path.insert(0, str(GENERATOR))

import check_member_optionality as cmo  # noqa: E402


def test_python_positional_only_marker_is_not_a_parameter():
    src = (
        "class Sandbox:\n"
        "    def execute(self, command: str, /, *, cancellation: Cancellation | None = None, **options: Unpack[types._SandboxExecuteOptions]) -> str:\n"
        "        pass\n"
        "    def run(self, a: str, b: int, /, **options: Unpack[types.X]) -> str:\n"
        "        pass\n"
    )
    cmo.PARSE_FAILURES.clear()
    table = cmo._py(src)
    assert table[("Sandbox", "execute")] == ["command"]
    assert table[("Sandbox", "run")] == ["a", "b"]
    assert cmo.PARSE_FAILURES == []


def test_an_unreadable_python_parameter_is_recorded_not_raised():
    cmo.PARSE_FAILURES.clear()
    table = cmo._py("class A:\n    def m(self, @bad, ok: str) -> None:\n        pass\n")
    assert table[("A", "m")] == ["ok"]
    assert cmo.PARSE_FAILURES == [("python", "A.m", "@bad")]
    cmo.PARSE_FAILURES.clear()


def test_an_unreadable_typescript_parameter_is_recorded_not_raised():
    cmo.PARSE_FAILURES.clear()
    table = cmo._ts("export class A {\n  m({ a, b }: Pair, ok: string): void {\n  }\n}\n")
    assert table[("A", "m")] == ["ok"]
    assert [f[:2] for f in cmo.PARSE_FAILURES] == [("typescript", "A.m")]
    cmo.PARSE_FAILURES.clear()


def test_a_carried_member_is_read_from_api_json_including_internal_methods():
    import json
    api = json.loads((GENERATOR / "describe/api.json").read_text(encoding="utf-8"))
    assert "Workflow.run_step" in cmo.carried_by(api, "WorkflowCallbackStepRunRequest", "workflow_id")
    assert "Workflow.run_step_plain" in cmo.carried_by(api, "WorkflowRunStepRequest", "workflow_id")  # an internal method
    assert cmo.carried_by(api, "ContextAgentToolsRequest", "default_key") == ["ProgressiveContext.agent_tools"]
    assert cmo.carried_by(api, "SandboxExecuteRequest", "command") == []  # a positional parameter is not carried
    assert "carried member left out of the type" in cmo.absent_kind(api, "WorkflowRunStepRequest", "workflow_id")
    assert "carried" not in cmo.absent_kind(api, "SandboxExecuteRequest", "command")


RUST_SRC = """pub struct RunRequest {
    pub subagents: Option<Vec<Subagent>>,
    pub subagent_definitions: Vec<SubagentDefinition>,
    pub strict_definitions: Vec<SubagentDefinition>,
}

struct RunRequestWire {
    #[serde(skip)]
    subagents: Option<Vec<Subagent>>,
    #[serde(rename = "subagents", default, skip_serializing_if = "Vec::is_empty")]
    subagent_definitions: Vec<SubagentDefinition>,
    #[serde(rename = "strict", default)]
    strict_definitions: Vec<SubagentDefinition>,
}
"""


def test_a_rust_member_whose_wire_key_is_another_members_name_is_read_by_its_own_name(monkeypatch):
    monkeypatch.setattr(cmo, "all_text", lambda sdk: RUST_SRC)
    got = cmo.scan_rust()
    assert got[("RunRequest", "subagents")] == ("optional", False)  # the host list
    assert got[("RunRequest", "subagent_definitions")] == ("plain", False)  # omitted when empty
    assert got[("RunRequest", "strict_definitions")] == ("required", False), "a renamed member that is always sent is still required"


def test_only_a_wire_key_that_is_another_members_name_is_looked_up_by_name():
    api = {"types": {"T": {"kind": "struct", "fields": [
        {"name": "subagents", "key": "host_subagents", "host": {"kind": "subagents"}},
        {"name": "subagent_definitions", "key": "subagents", "host": None},
        {"name": "blob_table_handle", "key": "blob_table", "host": None}]}}, "classes": {}}
    assert cmo.member_names(api) == {("T", "subagents"): "subagent_definitions"}


def test_a_source_that_exists_but_yields_no_member_fails_the_gate_instead_of_passing(monkeypatch):
    monkeypatch.setitem(cmo.SCANNERS, "python", lambda: {})
    assert cmo.main([]) == 2


def test_java_constructor_options_value_is_not_a_positional_member(tmp_path, monkeypatch):
    src = (
        "public final class DocumentIndex {\n"
        "  public DocumentIndex(String source, DocumentIndexOptions options) {\n"
        "  }\n"
        "}\n"
    )
    (tmp_path / "DocumentIndex.java").write_text(src, encoding="utf-8")
    monkeypatch.setattr(cmo, "generated_files", lambda sdk: [tmp_path / "DocumentIndex.java"])
    table = cmo._java(tmp_path)
    assert table[("DocumentIndex", "document_index")] == ["source"]


def test_a_csharp_keyword_parameter_escaped_with_at_is_read_by_its_name():
    import re

    part = "string? @namespace = default"
    pm = re.match(r"\s*(.+?)\s+@?(\w+)(\s*=\s*.+)?$", part)
    assert pm and pm.group(2) == "namespace"
    assert cmo.EAGER_OPTIONS["HttpServerOptionsInit"] == "HttpServer"  # `HttpServerOptions` is a schema type: the handle's options are `...Init`
    assert cmo.EAGER_OPTIONS["SandboxOptions"] == "Sandbox"


def test_a_csharp_method_written_as_one_expression_is_read():
    source = "public sealed class Events\n{\n    public CoreEvent? Next() => Advance(null);\n    public CoreEvent? Pull(string key, Func<int> f = Of(1)) => Go(key, (f));\n}\n"
    table = cmo._cs(source)
    assert (table[("Events", "next")], table[("Events", "pull")]) == ([], ["key"])
    assert cmo.RETS[("csharp", "Events", "next")] == "CoreEvent?"
    counts, bad = cmo.csharp_methods({"classes": {"SessionEventStream": cmo._API["classes"]["SessionEventStream"]}})
    assert (counts["method_not_found"], bad) == (0, [])


def test_every_described_read_only_member_is_rendered():
    assert not any(cmo.check_read_only(cmo._API).values())


def test_a_described_read_only_member_that_no_sdk_renders_is_found_in_all_six():
    row = {"name": "not_emitted", "field": "not_emitted", "type": {"k": "string"}, "optional": True}
    for kind in ("properties", "close_properties", "shadowed_properties"):
        found = cmo.check_read_only({"classes": {"Fleet": {"internal": False, kind: [row]}}})
        assert {sdk: [f[:2] for f in rows] for sdk, rows in found.items()} == {s: [("Fleet", "not_emitted")] for s in cmo.SDKS}, kind


def test_a_read_only_member_that_is_not_rendered_fails_the_gate(monkeypatch, capsys):
    scan = cmo.scan_signatures

    def without_fleet_warnings():
        return {sdk: {k: v for k, v in table.items() if k != ("Fleet", "warnings")} for sdk, table in scan().items()}

    monkeypatch.setattr(cmo, "scan_signatures", without_fleet_warnings)
    assert cmo.main([]) == 1
    assert capsys.readouterr().out.count("Fleet.warnings: expected a read-only member, rendered not rendered") == len(cmo.SDKS)


def test_one_sdk_that_drops_a_read_only_member_is_named(tmp_path, monkeypatch):
    api = {"classes": {"Pad": {"internal": False, "properties": [{"name": "node_id"}], "shadowed_properties": [{"name": "path"}]}}}
    full = {("Pad", "node_i_d"): [], ("Pad", "path"): [], ("Pad", "get_path"): []}
    sigs = {s: full for s in cmo.SDKS}
    assert not any(cmo.check_read_only(api, sigs, set()).values())
    without = {**sigs, "go": {("Pad", "node_i_d"): [], ("Pad", "path"): []}}  # Go reads a shadowed member as GetPath
    assert {s: f for s, f in cmo.check_read_only(api, without, set()).items() if f} == {"go": [("Pad", "path", "a read-only member", "not rendered")]}
    lost = {}  # and Java as get_path: `path` alone is the member the caller sets
    for getter in ("", "  public String getPath() {\n    return null;\n  }\n"):
        body = "public final class Pad {\n  public String nodeId() {\n    return null;\n  }\n  public String path() {\n    return null;\n  }\n" + getter + "}\n"
        (tmp_path / "Pad.java").write_text(body, encoding="utf-8")
        monkeypatch.setattr(cmo, "generated_files", lambda sdk: [tmp_path / "Pad.java"])
        found = cmo.check_read_only(api, {**sigs, "java": cmo._java(tmp_path)}, set())
        lost[bool(getter)] = {sdk: rows for sdk, rows in found.items() if rows}
    assert lost == {False: {"java": [("Pad", "path", "a read-only member", "not rendered")]}, True: {}}
    source = "public sealed class Pad\n{\n    public string? Path => _created?.Path;\n}\n"
    assert cmo.csharp_read_only(source) == {("Pad", "path")}


def test_a_list_whose_empty_value_means_something_is_optional_where_unset_is_empty():
    marked = {"key": "names", "render": "plain", "empty_is_a_value": True}
    api = {"types": {"T": {"fields": [marked, {"key": "other", "render": "plain"}]}}, "classes": {"C": {"members": [marked]}}}
    assert cmo.empty_values(api) == {("T", "names"), ("C", "names")}
    assert {sdk: cmo.wanted("plain", sdk, True) for sdk in ("go", "rust", "python")} == {"go": "plain", "rust": "optional", "python": "optional"}
    assert cmo.wanted("plain", "rust", False) == "plain"
    assert cmo.wanted("required", "rust", True) == "required"
