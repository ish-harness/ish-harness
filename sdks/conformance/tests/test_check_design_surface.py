"""The parser of `check_design_surface.py`, exercised on the design document itself, and the comparison on a lock built
from that document (which must be clean) and on the same lock with one row damaged each way (which must not be)."""

import collections
import sys
from pathlib import Path

CONFORMANCE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(CONFORMANCE))

import check_design_surface as cds  # noqa: E402

SPEC = cds.parse_spec(cds.DOC.read_text(encoding="utf-8"))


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
    outstanding = cds.check(SPEC, lock_for(SPEC))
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
    assert cds.check(spec, lock) == []
    assert any("Box.put differs" in line for line in cds.check(spec, lock.replace("-> int", "-> str")))
    assert any("OldBox" in line for line in cds.check(spec, lock + "ish.facades: class OldBox()\nish.facades: def OldBox.handle_id(self) -> str\n"))
    assert any("Box.extra" in line for line in cds.check(spec, lock + "ish.facades: def Box.extra(self) -> None\n"))
    assert any("IshClient.box_internal" in line for line in cds.check(spec, lock + "ish.client: def IshClient.box_internal(self) -> None\n"))


def test_every_kind_of_damage_is_reported():
    lock = lock_for(SPEC)
    assert any("Fleet.cancel" in line for line in cds.check(SPEC, lock.replace("def Fleet.cancel(self, job_id: str)", "def Fleet.cancel(self, id: str)")))
    assert any("Fleet.cancel" in line for line in cds.check(SPEC, lock.replace("def Fleet.cancel(", "def Fleet.cancel_all(")))
    assert any("must be gone" in line for line in cds.check(SPEC, lock + "\nish.client: class IshClient()"))
    assert any("must be gone" in line for line in cds.check(SPEC, lock + "\nish.facades: def AsyncDelegationFleet.handle_id(self) -> str"))
    assert any("does not list" in line for line in cds.check(SPEC, lock + "\nish.facades: def Fleet.extra(self) -> None"))
    assert any("not in the lock" in line for line in cds.check(SPEC, lock.replace("class Fleet()", "")))


def test_lock_lines_with_decorators_async_and_defaults_are_read():
    methods, classes = cds.parse_lock(
        "ish.agent: @classmethod async def A.make_async(cls, x: int=1) -> A\n"
        "ish.agent: class A()\n"
        "ish.agent: field A.x: int = 1\n"
    )
    assert ("A", "make_async") in methods and classes == {"A"}
    assert cds.params_match("x: int = 1", methods[("A", "make_async")][0].params)
    assert cds.params_match("cases", "self, cases: list[T]")
