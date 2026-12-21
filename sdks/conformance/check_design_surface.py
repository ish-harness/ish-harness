#!/usr/bin/env python3
"""The generated Python API lock must equal the "After" column of the current design document, sections 5 and 6.

The design document of the current release (docs/design/0.2.1-before-after.md) is the acceptance specification of 0.2.1; the one of 0.2.0
(docs/design/simple-api-before-after.md) stays as the record of that release and is parsed by the same rules. This check is how the
implementation is held to the document, row by row. It reads `sdks/generator/api/python.txt` (the Python API lock, `api_lock.py --update`) and the document, and reports
every row that is outstanding. Exit status 1 if any row is, 0 if none.

What a row requires
  * A signature row (`Cls.method(params) -> result`, `Cls(params)`): the lock declares that method (that constructor)
    with the same parameters and result. `types.` qualifiers, spaces around `=` and `|`, and the receiver (`self`/`cls`)
    do not count. A parameter written without an annotation (`cases`) accepts any annotation; `(…)` accepts any
    parameters.
  * A name row of section 6 (`Cls.method`, `Cls(…)`): the lock declares that member / that class.
  * A removed row (After is `—`, or "internal"/"removed" in section 6): the old member is not in the lock. Where the
    heading is `(internal)` or renames a class, the old class is not in the lock either.
  * Nothing else: a method (outside dunders and the `_async` twin of a documented method) that the lock declares on a
    class of the document and the document does not list is reported as unexpected, and `IshClient`/`ClientOptions` are
    gone.

What differs per document (DocRules): the classes that must be gone (`IshClient`, `ClientOptions` in both; `AcpServer` from 0.2.1) and whether
section 6 is keyed by `IshClient` method names (0.2.0) or by operation names (0.2.1).

Usage: check_design_surface.py [--lock PATH] [--doc PATH] [--quiet]
"""

from __future__ import annotations

import argparse
import re
import sys
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
API = ROOT / "sdks/generator/describe/api.json"
DOC_020 = ROOT / "docs/design/simple-api-before-after.md"
DOC_021 = ROOT / "docs/design/0.2.1-before-after.md"
DOC = DOC_021  # the document of the current release
LOCK = ROOT / "sdks/generator/api/python.txt"


@dataclass(frozen=True)
class DocRules:
    """What differs between the design documents."""

    removed_classes: tuple  # classes that no longer exist at all, whatever the document's headings say
    client_keyed: bool  # section 6 rows are `IshClient` method names (0.2.0), checked gone from `IshClient`; 0.2.1 keys them by operation
    methods_only: bool  # a row written as a call (`Context.storage_directory() -> str`) is a method: the lock must not declare a `@property` (0.2.1, plan D.3)


# 0.2.0: the client is gone. 0.2.1 adds the class that `Agent.serve_acp()` and `AgentSession` replace.
RULES_020 = DocRules(removed_classes=("IshClient", "ClientOptions"), client_keyed=True, methods_only=False)
RULES_021 = DocRules(removed_classes=("IshClient", "ClientOptions", "AcpServer"), client_keyed=False, methods_only=True)
REMOVED_CLASSES = RULES_021.removed_classes


def rules_for(doc: Path) -> DocRules:
    """The rules of a design document, chosen by its file: the 0.2.0 file keeps the 0.2.0 rules."""
    return RULES_020 if Path(doc).name == DOC_020.name else RULES_021


# ----------------------------------------------------------------------------------------------------------------------
# The document
# ----------------------------------------------------------------------------------------------------------------------


@dataclass
class Row:
    line: int
    section: str  # "5" or "6"
    heading: str  # the current `###` heading text ("" in section 6)
    before: str  # the Before cell, backticks removed
    after: str  # the After cell, backticks removed ("—" for removed)
    note: str  # the Change cell (section 5 only)
    kind: str = ""  # sig | name | removed | ctor-name
    cls: str = ""
    member: str = ""  # "" for a constructor
    params: str | None = None  # text between the parentheses; None = not a signature
    result: str | None = None


@dataclass
class Heading:
    old: str
    new: str
    internal: bool
    line: int


@dataclass
class Spec:
    rows: list[Row] = field(default_factory=list)
    headings: list[Heading] = field(default_factory=list)


def split_cells(line: str) -> list[str]:
    """Cells of a markdown table row; `\\|` is a literal bar (also inside code spans)."""
    body = line.strip()
    if body.startswith("|"):
        body = body[1:]
    if body.endswith("|") and not body.endswith("\\|"):
        body = body[:-1]
    cells, current, i = [], [], 0
    while i < len(body):
        if body[i] == "\\" and i + 1 < len(body) and body[i + 1] == "|":
            current.append("|")
            i += 2
            continue
        if body[i] == "|":
            cells.append("".join(current).strip())
            current = []
        else:
            current.append(body[i])
        i += 1
    cells.append("".join(current).strip())
    return cells


def code_span(cell: str) -> str | None:
    """The text of the first backtick span of a cell, or None when the cell has none."""
    m = re.search(r"`([^`]+)`", cell)
    return m.group(1) if m else None


def split_signature(text: str) -> tuple[str, str, str | None, str | None] | None:
    """`Cls.member(params) -> result` or `Cls(params)` -> (cls, member, params, result); None if not a call."""
    m = re.match(r"^([A-Za-z_][A-Za-z0-9_]*)(?:\.([A-Za-z_][A-Za-z0-9_]*))?\(", text)
    if m is None:
        return None
    depth, i = 0, m.end() - 1
    start = i + 1
    while i < len(text):
        if text[i] in "([{":
            depth += 1
        elif text[i] in ")]}":
            depth -= 1
            if depth == 0:
                break
        i += 1
    else:
        return None
    params = text[start:i]
    rest = text[i + 1 :].strip()
    result = rest[2:].strip() if rest.startswith("->") else None
    return m.group(1), m.group(2) or "", params, result


def parse_spec(text: str) -> Spec:
    spec = Spec()
    section, heading = "", ""
    in_table_header = False
    for number, line in enumerate(text.split("\n"), 1):
        h2 = re.match(r"^## (\d+)\.", line)
        if h2:
            section, heading = h2.group(1), ""
            continue
        if section not in ("5", "6"):
            continue
        h3 = re.match(r"^### (.+)$", line)
        if h3:
            heading = h3.group(1).strip()
            names = re.findall(r"`([^`]+)`", heading)
            if names:
                spec.headings.append(Heading(names[0], names[1] if len(names) > 1 else names[0], "(internal)" in heading, number))
            continue
        if not line.startswith("|"):
            in_table_header = False
            continue
        cells = split_cells(line)
        if all(re.fullmatch(r":?-{3,}:?", c) for c in cells):
            continue
        if cells[0].startswith("Before") or "method (0.1.8)" in cells[0]:  # both documents head every table with "Before (...)"
            in_table_header = True
            continue
        if len(cells) < 2:
            continue
        before, after = code_span(cells[0]) or cells[0], cells[1]
        after_code = code_span(after)
        row = Row(number, section, heading, before, after_code if after_code is not None else after, cells[2] if len(cells) > 2 else "")
        classify(row)
        spec.rows.append(row)
    return spec


def classify(row: Row) -> None:
    after = row.after.strip()
    if after in ("—", "-") or after.startswith("internal") or after.startswith("removed"):
        row.kind = "removed"
        return
    m = re.match(r"^([A-Za-z_]\w*)\(([A-Za-z_]\w*)=", after)
    if m:  # `Agent(context=)`: the member the class takes in place of the old handle accessor
        row.kind, row.cls, row.member = "member", m.group(1), m.group(2)
        return
    sig = split_signature(after)
    if sig is not None:
        row.cls, row.member, row.params, row.result = sig
        if row.params.strip() in ("…", "...") and row.section == "6":
            row.kind = "ctor-name"
        else:
            row.kind = "sig"
        return
    m = re.match(r"^([A-Za-z_][A-Za-z0-9_]*)\.([A-Za-z_][A-Za-z0-9_]*)\b", after)
    if m:
        row.kind, row.cls, row.member = "name", m.group(1), m.group(2)
        return
    row.kind = "unparsed"


# ----------------------------------------------------------------------------------------------------------------------
# The lock
# ----------------------------------------------------------------------------------------------------------------------


@dataclass
class Decl:
    cls: str
    member: str  # "" for the class itself
    params: str
    result: str
    text: str
    prop: bool = False  # declared `@property`


def normalise(text: str) -> str:
    text = text.replace("types.", "")
    text = re.sub(r"\s*([=|,:])\s*", lambda m: m.group(1) + (" " if m.group(1) in ",:" else ""), text)
    text = re.sub(r"\s+", " ", text).strip()
    return text.rstrip(",").strip()


def split_params(params: str) -> list[str]:
    parts, depth, current = [], 0, []
    for ch in params:
        if ch in "([{":
            depth += 1
        elif ch in ")]}":
            depth -= 1
        if ch == "," and depth == 0:
            parts.append("".join(current).strip())
            current = []
        else:
            current.append(ch)
    tail = "".join(current).strip()
    if tail:
        parts.append(tail)
    return [p for p in parts if p]


def parse_lock(text: str) -> tuple[dict[tuple[str, str], list[Decl]], set[str]]:
    """Methods by (class, member) and the set of class names."""
    methods: dict[tuple[str, str], list[Decl]] = {}
    classes: set[str] = set()
    for raw in text.split("\n"):
        m = re.match(r"^[\w.]+: (?:(?:@\w+(?:\([^)]*\))?) )*(?:async )?(def|class) ([A-Za-z_]\w*)(?:\.(\w+))?(.*)$", raw)
        if not m:
            continue
        kind, name, member, rest = m.groups()
        if kind == "class":
            classes.add(name)
            continue
        if member is None:
            continue
        sig = split_signature("x" + rest) if rest.startswith("(") else None
        params, result = (sig[2], sig[3]) if sig else ("", None)
        methods.setdefault((name, member), []).append(Decl(name, member, params or "", result or "", raw, "@property " in raw.split(": ", 1)[1].split("def ")[0]))
    return methods, classes


def drop_receiver(params: str) -> list[str]:
    parts = split_params(params)
    if parts and parts[0] in ("self", "cls"):
        parts = parts[1:]
    return parts


def params_match(doc_params: str, decl_params: str) -> bool:
    doc = split_params(doc_params)
    if doc in (["…"], ["..."]):
        return True
    have = drop_receiver(decl_params)
    if len(doc) != len(have):
        return False
    for want, got in zip(doc, have):
        want, got = normalise(want), normalise(got)
        if want == got:
            continue
        # an unannotated name in the document accepts any annotation (and a default)
        bare = re.sub(r"=.*$", "", want).strip()
        if re.fullmatch(r"[*\w]+", bare) and (got == bare or got.startswith(bare + ":") or got.startswith(bare + "=")):
            continue
        return False
    return True


def options_names(cls: str, member: str) -> list[str] | None:
    """The names of the options of the described method `cls.member` (api.json `options.names`), or None when it is no described method."""
    import json
    base = member[: -len("_async")] if member.endswith("_async") else member
    api = json.loads(API.read_text(encoding="utf-8"))
    for me in api["classes"].get(cls, {}).get("methods", []):
        if me["name"] == base:
            names = list(me["options"]["names"])
            if api["types"].get(me.get("request") or "", {}).get("extra") == "send":
                names.append("extra")  # contract section 23: an open request the caller builds takes unknown members as `extra`
            return names
    return None


def lock_options(lock_text: str, params: str) -> set[str] | None:
    """The keys of the TypedDict a declaration's `**x: Unpack[types.T]` names (private `_<Request>Options` or a public request), from the lock."""
    m = re.search(r"\*\*\w+: Unpack\[(?:types\.)?(\w+)\]", params)
    if m is None:
        return None
    return set(re.findall(rf"^[\w.]+: field {m.group(1)}\.(\w+):", lock_text, re.M))


def result_match(doc_result: str | None, decl_result: str) -> bool:
    if doc_result is None:
        return True
    return normalise(doc_result) == normalise(decl_result)


# ----------------------------------------------------------------------------------------------------------------------
# The comparison
# ----------------------------------------------------------------------------------------------------------------------

DUNDER = re.compile(r"^__\w+__$")


def contradicting_rows(spec: Spec) -> set[int]:
    """Lines of section 6 that name a member of a class section 5 lists, which section 5 does not list for it."""
    listed = {(r.cls, r.member or "__init__") for r in spec.rows if r.section == "5" and r.kind in ("sig", "name", "ctor-name")}
    owned = {r.cls for r in spec.rows if r.section == "5" and r.kind in ("sig", "name", "ctor-name")}
    return {
        r.line for r in spec.rows
        if r.section == "6" and r.kind in ("sig", "name") and r.member and r.cls in owned and (r.cls, r.member) not in listed
    }


def check(spec: Spec, lock_text: str, rules: DocRules = RULES_021) -> list[str]:
    methods, classes = parse_lock(lock_text)
    outstanding: list[str] = []

    def missing(row: Row, what: str) -> None:
        outstanding.append(f"before-after:{row.line}: {what}")

    wanted: dict[str, set[str]] = {}  # class -> documented member names
    # Section 5 is authoritative for the members of the classes it lists. A section 6 row that names a member of such a class that
    # section 5 does not list contradicts the document: it is reported (it is a defect of the design document, fixed there first)
    # and the lock is not asked to satisfy both.
    contradictions = contradicting_rows(spec)
    for row in spec.rows:
        if row.kind in ("sig", "name", "ctor-name") and row.cls and row.line not in contradictions:
            wanted.setdefault(row.cls, set()).add(row.member or "__init__")
    for row in spec.rows:
        if row.line in contradictions:
            outstanding.append(f"before-after:{row.line}: design document defect: section 6 maps `{row.before}` to {row.cls}.{row.member}, "
                               "which section 5 does not list for that class (removed, internal or renamed there)")
            continue
        if row.kind == "member":
            takes = any(
                f"field {row.cls}.{row.member}:" in line or f"field {row.cls}.{row.member} " in line for line in lock_text.split("\n")
            ) or any(
                re.search(rf"(?:^|[ ,(*]){row.member}\s*[:=,)]", d.params) for d in methods.get((row.cls, "__init__"), [])
            )
            if not takes:
                missing(row, f"{row.cls} does not take the member `{row.member}` (the lock has no field or constructor parameter for it)")
            continue
        if row.kind == "unparsed":
            outstanding.append(f"before-after:{row.line}: cannot parse the After cell {row.after!r} (the parser or the document needs fixing)")
        elif row.kind in ("sig", "name", "ctor-name"):
            key = (row.cls, row.member or "__init__")
            if row.member == "":
                if row.cls not in classes:
                    missing(row, f"class {row.cls} is not in the lock")
                    continue
                if row.kind == "ctor-name":
                    continue
                if key not in methods:
                    if row.params and row.params.strip():
                        missing(row, f"{row.cls}({row.params}): the lock has no constructor for it")
                    continue
                decls = methods[key]
            else:
                if key not in methods:
                    missing(row, f"{row.cls}.{row.member} is not in the lock" + (f" (wanted {row.after})" if row.kind == "sig" else ""))
                    continue
                decls = methods[key]
            if row.kind == "sig":
                if not any(params_match(row.params or "", d.params) and result_match(row.result, d.result) and not (rules.methods_only and d.prop and row.member)
                           for d in decls):
                    have = "; ".join(d.text.split(": ", 1)[1] for d in decls)
                    missing(row, f"{row.cls}.{row.member or '__init__'} differs.\n        wanted {row.after}\n        lock   {have}")
                elif row.member and re.search(r"\*\*(?:options|overrides)\b", row.params or ""):
                    # the options value is compared by its members against api.json `options.names`, not by the name of its type
                    want = options_names(row.cls, row.member)
                    for d in decls:
                        got = lock_options(lock_text, d.params)
                        if want is not None and got is not None and got != set(want):
                            missing(row, f"{row.cls}.{row.member}: the options value has keys {sorted(got)}, api.json options.names is {sorted(want)} "
                                         f"(missing {sorted(set(want) - got)}, extra {sorted(got - set(want))})")
                            break
        elif row.kind == "removed":
            m = re.match(r"^([A-Za-z_]\w*)\.([A-Za-z_]\w*)", row.before)
            if m is not None:
                old_cls, old_member = m.groups()
                for member in (old_member, old_member + "_async"):
                    if (old_cls, member) in methods and not (old_cls in wanted and old_member in wanted[old_cls]):
                        missing(row, f"{old_cls}.{member} must be gone (After: {row.after})")
            if row.section == "6" and rules.client_keyed:  # the row is keyed by the IshClient method name
                for member in (row.before, row.before + "_async"):
                    if ("IshClient", member) in methods:
                        missing(row, f"IshClient.{member} must be gone ({row.after})")
    for old in rules.removed_classes:
        if old in classes:
            outstanding.append(f"before-after:section 6: class {old} must be gone")
    for heading in spec.headings:
        if heading.internal and heading.old in classes and heading.old not in wanted:
            outstanding.append(f"before-after:{heading.line}: internal class {heading.old} must be gone")
        if heading.old != heading.new and heading.old in classes and heading.old not in wanted:
            outstanding.append(f"before-after:{heading.line}: class {heading.old} must be renamed to {heading.new}")
    for cls, names in sorted(wanted.items()):
        for (owner, member), decls in sorted(methods.items()):
            if owner != cls or DUNDER.match(member) or member.startswith("_"):
                continue
            base = member[: -len("_async")] if member.endswith("_async") else member
            if base in names:
                continue
            outstanding.append(f"lock: {cls}.{member} is declared but the document does not list it ({decls[0].text.split(': ', 1)[1]})")
    return outstanding


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--lock", type=Path, default=LOCK)
    parser.add_argument("--doc", type=Path, default=DOC)
    parser.add_argument("--quiet", action="store_true", help="print only the count")
    args = parser.parse_args(argv)
    spec = parse_spec(args.doc.read_text(encoding="utf-8"))
    if not any(row.kind != "unparsed" for row in spec.rows):
        raise ValueError(f"no judged design rows in {args.doc}")
    outstanding = check(spec, args.lock.read_text(encoding="utf-8"), rules_for(args.doc))
    judged = sum(1 for r in spec.rows if r.kind != "unparsed")
    if not args.quiet:
        for line in outstanding:
            print(line)
    print(f"design surface: {len(spec.rows)} rows ({judged} judged), {len(outstanding)} outstanding", file=sys.stderr)
    return 1 if outstanding else 0


if __name__ == "__main__":
    sys.exit(main())
