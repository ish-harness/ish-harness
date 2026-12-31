"""The parser of `check_design_surface.py`, exercised on the design documents themselves (the 0.2.0 file with the 0.2.0 rules, the 0.2.1 file with the 0.2.1 rules), and the comparison on a lock built
from that document (which must be clean) and on the same lock with one row damaged each way (which must not be)."""

import collections
import re
import sys
from pathlib import Path

import pytest

CONFORMANCE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(CONFORMANCE))

import check_design_surface as cds  # noqa: E402

SPEC = cds.parse_spec(cds.DOC_020.read_text(encoding="utf-8"))  # the assertions below are the 0.2.0 file's, with the 0.2.0 rules
SPEC_021 = cds.parse_spec(cds.DOC_021.read_text(encoding="utf-8"))


def check(spec, lock):
    """The comparison under the rules of the 0.2.0 document."""
    return cds.check(spec, lock, cds.RULES_020)


def lock_for(spec):
    """A lock that declares exactly what the document's After column says."""
    lines, classes = [], set()
    skipped = cds.contradicting_rows(spec)
    for row in spec.rows:
        if row.kind == "member":
            lines.append(f"ish.agent: field {row.cls}.{row.member}: Any = None")
        if row.kind not in ("sig", "name", "ctor-name") or row.line in skipped:
            continue
        classes.add(row.cls)
        if row.kind == "name":
            lines.append(f"ish.facades: def {row.cls}.{row.member}(self) -> None")
        elif row.kind == "sig" or row.member == "":
            member = row.member or "__init__"
            params = "" if (row.params or "").strip() in ("…", "...") else row.params
            receiver = "self, " if params else "self"
            result = row.result or "None"
            lines.append(f"ish.facades: def {row.cls}.{member}({receiver}{params}) -> {result}")
            options = re.search(r"\*\*\w+: Unpack\[(?:types\.)?(\w+)\]", params or "")
            if options and row.member:  # the TypedDict the call takes its options as: its keys are api.json `options.names`
                lines += [f"ish.types: field {options.group(1)}.{key}: Any" for key in sorted(cds.options_names(row.cls, row.member) or [])]
    lines += [f"ish.facades: class {c}()" for c in sorted(classes)]
    return "\n".join(lines)


def test_split_cells_keeps_escaped_bars():
    cells = cds.split_cells("| `A.f(x: int \\| None) -> str` | `B.f() -> str` | note |")
    assert cells == ["`A.f(x: int | None) -> str`", "`B.f() -> str`", "note"]


def test_split_signature():
    assert cds.split_signature("Fleet.cancel(job_id: str) -> types.R") == ("Fleet", "cancel", "job_id: str", "types.R")
    assert cds.split_signature("A2aRouter(**options: Unpack[types.X])") == ("A2aRouter", "", "**options: Unpack[types.X]", None)
    assert cds.split_signature("A.f(cb: Callable[[int], str] = None) -> list[int]")[2] == "cb: Callable[[int], str] = None"
    assert cds.split_signature("AcpServer(…)")[2] == "…"
    assert cds.split_signature("internal") is None


def test_document_is_parsed_completely():
    kinds = collections.Counter(row.kind for row in SPEC.rows)
    assert kinds["unparsed"] == 0, [r.line for r in SPEC.rows if r.kind == "unparsed"]
    assert kinds["sig"] > 300 and kinds["name"] > 200 and kinds["removed"] > 400, kinds
    sig_rows = [r for r in SPEC.rows if r.kind == "sig"]
    assert all(r.cls and r.params is not None for r in sig_rows)
    # section 6 covers every operation and entry method of IshClient
    assert sum(1 for r in SPEC.rows if r.section == "6") >= 485
    assert any(h.old == "AsyncDelegationFleet" and h.new == "Fleet" for h in SPEC.headings)
    assert any(h.old == "ModelProviders" and h.internal for h in SPEC.headings)


def test_a_lock_that_says_what_the_document_says_leaves_only_the_documents_own_contradictions():
    outstanding = check(SPEC, lock_for(SPEC))
    assert all("design document defect" in line for line in outstanding), outstanding[:5]


CONSISTENT = """
## 5. Facades

### `OldBox` → `Box`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `OldBox.create(client: IshClient) -> OldBox` | `Box(size: int)` | constructor |
| `OldBox.put(request: PutRequest) -> PutResponse` | `Box.put(item: str, *, cancellation: Cancellation \\| None = None, **options: Unpack[types.PutRequest]) -> int` | 1 positional |
| `OldBox.handle_id() -> str` | — | removed |

## 6. IshClient methods

| `IshClient` method (0.1.8) | After (proposed) |
|---|---|
| `box_put` | `Box.put` |
| `box_create` | `Box(…)` |
| `box_internal` | internal |
"""


def test_a_consistent_document_and_its_lock_are_clean_and_each_damage_is_reported():
    spec = cds.parse_spec(CONSISTENT)
    lock = (
        "ish.facades: class Box()\n"
        "ish.facades: def Box.__init__(self, size: int) -> None\n"
        "ish.facades: def Box.put(self, item: str, *, cancellation: Cancellation | None=None, **options: Unpack[PutRequest]) -> int\n"
        "ish.facades: async def Box.put_async(self, item: str) -> int\n"
    )
    assert check(spec, lock) == []
    assert any("Box.put differs" in line for line in check(spec, lock.replace("-> int", "-> str")))
    assert any("OldBox" in line for line in check(spec, lock + "ish.facades: class OldBox()\nish.facades: def OldBox.handle_id(self) -> str\n"))
    assert any("Box.extra" in line for line in check(spec, lock + "ish.facades: def Box.extra(self) -> None\n"))
    assert any("IshClient.box_internal" in line for line in check(spec, lock + "ish.client: def IshClient.box_internal(self) -> None\n"))


def test_every_kind_of_damage_is_reported():
    lock = lock_for(SPEC)
    assert any("Fleet.cancel" in line for line in check(SPEC, lock.replace("def Fleet.cancel(self, job_id: str, /)", "def Fleet.cancel(self, id: str, /)")))
    assert any("Fleet.cancel" in line for line in check(SPEC, lock.replace("def Fleet.cancel(", "def Fleet.cancel_all(")))
    assert any("must be gone" in line for line in check(SPEC, lock + "\nish.client: class IshClient()"))
    assert any("must be gone" in line for line in check(SPEC, lock + "\nish.facades: def AsyncDelegationFleet.handle_id(self) -> str"))
    assert any("does not list" in line for line in check(SPEC, lock + "\nish.facades: def Fleet.extra(self) -> None"))
    assert any("not in the lock" in line for line in check(SPEC, lock.replace("class Fleet()", "")))


def test_lock_lines_with_decorators_async_and_defaults_are_read():
    methods, classes = cds.parse_lock(
        "ish.agent: @classmethod async def A.make_async(cls, x: int=1) -> A\n"
        "ish.agent: class A()\n"
        "ish.agent: field A.x: int = 1\n"
    )
    assert ("A", "make_async") in methods and classes == {"A"}
    assert cds.params_match("x: int = 1", methods[("A", "make_async")][0].params)
    assert cds.params_match("cases", "self, cases: list[T]")


def test_a_positional_only_marker_is_part_of_the_row():
    """Python methods take their required members positional-only: the row's `/` must be in the lock, and a lock without it is outstanding."""
    row = "name: str, /, *, cancellation: Cancellation | None = None, **options: Unpack[types.X]"
    assert cds.params_match(row, "self, name: str, /, *, cancellation: Cancellation | None=None, **options: Unpack[types.X]")
    assert not cds.params_match(row, "self, name: str, *, cancellation: Cancellation | None=None, **options: Unpack[types.X]")


def test_every_documented_method_with_positional_members_declares_the_marker():
    unmarked = [r.after for r in SPEC.rows if r.kind == "sig" and r.member and r.params and r.params.strip() not in ("…", "...")
                and not r.params.lstrip().startswith("*") and "/" not in cds.split_params(r.params)
                and not any(p.endswith("=") for p in cds.split_params(r.params))]
    assert unmarked == [], unmarked[:5]


def test_the_options_value_is_compared_by_its_keys_not_by_the_name_of_its_type():
    rows = [r for r in SPEC.rows if (r.cls, r.member) == ("Sandbox", "execute") and r.kind == "sig"]
    assert rows and "**options" in rows[0].params
    spec = cds.Spec(rows=rows, headings=[]) if hasattr(cds, "Spec") else SPEC
    names = cds.options_names("Sandbox", "execute")
    assert names and "timeout" in names
    def lock(keys):
        fields = "".join(f"ish.types: field _SandboxExecuteRequestOptions.{k}: int\n" for k in keys)
        return ("ish.facades: class Sandbox()\n"
                "ish.facades: def Sandbox.execute(self, command: str, /, *, cancellation: Cancellation | None=None, "
                "**options: Unpack[types._SandboxExecuteRequestOptions]) -> str\n" + fields)
    assert check(spec, lock(names)) == []
    wrong = check(spec, lock([n for n in names if n != "timeout"]))
    assert any("missing ['timeout']" in line for line in wrong), wrong
    assert any("extra ['bogus']" in line for line in check(spec, lock([*names, "bogus"])))


# ---- the 0.2.1 document -----------------------------------------------------------------------------------------------------------------


def check_021(spec, lock):
    return cds.check(spec, lock, cds.RULES_021)


def test_the_rules_follow_the_document():
    assert cds.rules_for(cds.DOC_020) is cds.RULES_020 and cds.rules_for(cds.DOC_021) is cds.RULES_021
    assert cds.DOC == cds.DOC_021
    assert "AcpServer" not in cds.RULES_020.removed_classes and "AcpServer" in cds.RULES_021.removed_classes
    assert {"IshClient", "ClientOptions"} <= set(cds.RULES_021.removed_classes)
    assert cds.RULES_020.client_keyed and not cds.RULES_021.client_keyed


def test_the_0_2_1_document_is_parsed_completely():
    kinds = collections.Counter(row.kind for row in SPEC_021.rows)
    assert kinds["unparsed"] == 0, [r.line for r in SPEC_021.rows if r.kind == "unparsed"]
    assert kinds["sig"] > 50 and kinds["name"] > 10 and kinds["removed"] >= 8, kinds
    assert all(r.cls and r.params is not None for r in SPEC_021.rows if r.kind == "sig")


def test_the_0_2_1_document_makes_the_creator_response_properties_methods_and_lists_the_new_classes():
    after = {(r.cls, r.member): r for r in SPEC_021.rows if r.kind in ("sig", "name")}
    storage = after[("Context", "storage_directory")]
    assert storage.kind == "sig" and storage.params.strip() == "", "storage_directory() is a method, not a property"
    assert ("Sandbox", "root_dir") in after and after[("Sandbox", "root_dir")].kind == "sig"
    for member in ("prompt", "prompt_parts", "cancel", "answer_permission", "set_mode", "set_config", "config", "jobs", "end_job", "events", "close"):
        assert ("AgentSession", member) in after, member
    assert ("AgentHttpServer", "address") in after and ("SessionEventStream", "close") in after


def test_the_0_2_1_lock_that_says_what_the_document_says_is_clean_and_acp_server_must_be_gone():
    lock = lock_for(SPEC_021)
    assert check_021(SPEC_021, lock) == []
    assert any("AcpServer.complete_turn must be gone" in line for line in check_021(SPEC_021, lock + "\nish.facades: def AcpServer.complete_turn(self) -> None"))
    assert any("class AcpServer must be gone" in line for line in check_021(SPEC_021, lock + "\nish.facades: class AcpServer()"))
    # the 0.2.0 rules do not ask for it: AcpServer is a class of that release
    assert not any("AcpServer" in line and "must be gone" in line for line in check(SPEC, lock_for(SPEC)))


def test_the_0_2_1_document_holds_the_property_to_method_change():
    lock = lock_for(SPEC_021)
    assert any("Context.storage_directory" in line for line in check_021(
        SPEC_021, lock.replace("def Context.storage_directory(self) -> str | None", "@property def Context.storage_directory(self) -> str | None")))
    assert any("Context.storage_directory is not in the lock" in line for line in check_021(
        SPEC_021, lock.replace("def Context.storage_directory(", "def Context.storage_dir(")))
    assert any("AgentSession.events is not in the lock" in line for line in check_021(SPEC_021, lock.replace("AgentSession.events(", "AgentSession.stream(")))
    assert any("AgentSession.extra" in line and "does not list" in line for line in check_021(SPEC_021, lock + "\nish.facades: def AgentSession.extra(self) -> None"))


def test_the_section_6_rows_of_0_2_1_are_keyed_by_operation_not_by_client_method():
    assert not any(r.kind not in ("removed",) for r in SPEC_021.rows if r.section == "6")
    # an `IshClient` declared in the lock is reported as a removed class, not matched against a section 6 row
    assert any("class IshClient must be gone" in line for line in check_021(SPEC_021, lock_for(SPEC_021) + "\nish.client: class IshClient()"))


def test_the_committed_python_lock_holds_the_current_design_document():
    # main() with no arguments reads the real lock (sdks/generator/api/python.txt) and the document of the current release; every row holds
    assert cds.LOCK == CONFORMANCE.parents[1] / "sdks/generator/api/python.txt" and cds.DOC == cds.DOC_021
    assert cds.main([]) == 0


# ---- the lines of the 0.2.0 locks that are gone ---------------------------------------------------------------------------------------------


def section_7(*rows, handles=""):
    return "\n".join(["## 7. Gone", "", *([f"`<handle>` stands for {handles}."] if handles else []), "",
                      "| Languages | Before (0.2.0) | After (0.2.1) |", "|---|---|---|", *rows])


def test_the_committed_document_names_every_line_that_is_gone_and_a_new_removal_is_reported():
    text = cds.DOC_021.read_text(encoding="utf-8")
    before = cds.locks_020()
    now = {language: (cds.LOCKS / f"{language}.txt").read_text(encoding="utf-8") for language in before}
    assert cds.unnamed_lines(text, cds.removed_lines(before, now)) == []
    for language, lost in (
        ("python", "ish.facades: def Sandbox.resolve(self, path: str, /) -> str"),
        ("typescript", "index: Sandbox.resolve(path: string): string"),
        ("go", "func ish.(*Sandbox) Resolve(path string) (result string, err error)"),
        ("csharp", "Classes.g/Sandbox: public string Resolve(string path)"),
        ("java", "Sandbox: public String resolve(String path)"),
        ("rust", "fn ish.Sandbox::resolve(&self, path: impl Into<String>) -> Result<String, Error>"),
    ):
        assert lost in now[language].split("\n"), lost
        gone = cds.removed_lines(before, {**now, language: now[language].replace(lost + "\n", "")})
        assert cds.unnamed_lines(text, gone) == [f"{language}: gone since 0.2.0 and named by no row of the document: {lost}"]


def test_main_fails_on_a_removal_the_document_does_not_name(tmp_path, monkeypatch, capsys):
    for language in cds.BLOBS_020:
        text = (cds.LOCKS / f"{language}.txt").read_text(encoding="utf-8")
        (tmp_path / f"{language}.txt").write_text(text.replace("func ish.(*Memory) Recall", "func ish.(*Memory) Remember"), encoding="utf-8")
    monkeypatch.setattr(cds, "LOCKS", tmp_path)
    assert cds.main([]) == 1
    out = capsys.readouterr().out
    assert "go: gone since 0.2.0" in out and "Recall" in out, out


def test_a_removal_that_only_a_wildcard_covers_is_reported_until_it_is_listed(tmp_path, monkeypatch, capsys):
    # `OtelExporter.*` of section 7 covers any member of it in the Rust lock
    for language in cds.BLOBS_020:
        lines = (cds.LOCKS / f"{language}.txt").read_text(encoding="utf-8").splitlines(keepends=True)
        kept = [line for line in lines if not (language == "rust" and line.startswith("fn ish.OtelExporter::exported_spans("))]
        assert language != "rust" or len(kept) == len(lines) - 1
        (tmp_path / f"{language}.txt").write_text("".join(kept), encoding="utf-8")
    copy = tmp_path / "wildcard"
    copy.write_text(cds.WILDCARD_LINES.read_text(encoding="utf-8"), encoding="utf-8")
    monkeypatch.setattr(cds, "LOCKS", tmp_path)
    monkeypatch.setattr(cds, "WILDCARD_LINES", copy)
    assert cds.main([]) == 1
    out = capsys.readouterr().out
    assert "rust: fn ish.OtelExporter::exported_spans(" in out and "covered by a wildcard only" in out, out
    assert cds.main(["--update"]) == 0 and cds.main([]) == 0
    monkeypatch.undo()  # the member is back: the longer list is reported too
    monkeypatch.setattr(cds, "WILDCARD_LINES", copy)
    assert cds.main([]) == 1
    assert "but not gone" in capsys.readouterr().out


def test_a_row_names_a_member_in_the_spelling_of_every_language():
    gone = {
        "python": ["ish.facades: @property def Box.root_dir(self) -> str | None", "ish.facades: async def Box.root_dir_async(self) -> str"],
        "typescript": ["index: Box.get root_dir(): string | undefined", "index: Box.rootDirAsync(): Promise<string>"],
        "go": ["func ish.(*Box) RootDir() (string, error)", "func ish.(*Box) RootDirWithAsync(o types.O) *Future[string]", 'field ish.Box.RootDir string `json:"root_dir"`'],
        "csharp": ["Classes.g/Box: public string? RootDir { get; set; }", "Classes.g/Box: public Task<string> RootDirAsync()"],
        "java": ["Box: public String getRootDir()", "Box: public Box withRootDir(String value)"],
        "rust": ["fn ish.Box::get_root_dir(&self) -> Result<String, Error>", "field ish.Box.root_dir: String"],
    }
    assert cds.unnamed_lines(section_7("| all | `Box.root_dir` | gone |"), gone) == []
    assert len(cds.unnamed_lines(section_7("| Go | `Box.root_dir` | gone |"), gone)) == sum(map(len, gone.values())) - 3
    # a type, its constructor and its members are three names
    lines = {"python": ["ish.facades: class Box()", "ish.facades: def Box.__init__(self) -> None", "ish.facades: def Box.put(self) -> None"]}
    for name, left in (("Box", 2), ("Box()", 2), ("Box.*", 2), ("Bo", 4), ("Box`, `Box()`, `Box.*", 0)):
        assert len(cds.unnamed_lines(section_7(f"| Python | `{name}` | gone |"), lines)) == left, name


def test_a_row_that_says_nothing_changed_names_nothing_and_a_row_without_a_removal_is_reported():
    gone = {"python": ["ish.facades: def Box.put(self) -> None"]}
    table = "## 5. Facades\n\n| Before (0.2.0) | After (0.2.1) | Change |\n|---|---|---|\n"
    assert len(cds.unnamed_lines(table + "| `Box.put() -> None` | `Box.put() -> None` | unchanged |", gone)) == 1
    assert cds.unnamed_lines(table + "| `Box.put() -> None` | — | removed |", gone) == []
    problems = cds.unnamed_lines(section_7("| Python | `Box.*`, `Lid.put` | gone |"), gone)
    assert len(problems) == 1 and "`Lid.put` names no line that is gone from the python lock" in problems[0]


def test_a_lock_line_of_section_7_holds_for_the_listed_handles_only():
    gone = {"java": ["Box: public Box withSize(long value)", "Note: public Note withText(String value)"]}
    row = "| Java | `<handle>: public <handle> with*(*)` | options |"
    assert cds.unnamed_lines(section_7(row, handles="`Box`"), gone) == ["java: gone since 0.2.0 and named by no row of the document: Note: public Note withText(String value)"]
    assert any("stands for Lid" in line for line in cds.unnamed_lines(section_7(row, handles="`Box`, `Note` and `Lid`"), gone))


def test_the_stored_locks_are_those_of_the_0_2_0_commit(tmp_path, monkeypatch):
    assert set(cds.locks_020()) == set(cds.LANGUAGES.values())
    monkeypatch.setitem(cds.BLOBS_020, "go", "0" * 40)
    with pytest.raises(ValueError, match="go.txt is not the lock of 0.2.0"):
        cds.locks_020()
