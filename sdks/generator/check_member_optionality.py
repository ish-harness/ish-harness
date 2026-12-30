#!/usr/bin/env python3
"""Gate: every generated data-type member is rendered in all six SDKs as the description says.

api.json (`types[X].fields[].render`, derived in build.py from `required`, `nullable`, `plain` and the type's `direction`) gives each
member of each struct type one of three states (decision of the owner, contract-description.md section 13):

  Types the caller builds (request-only): every member can be left unset in all six SDKs (Rust refuses a missing required one with
  invalid_argument), so a required member renders `optional`; an optional member renders `plain` where its zero value is the
  schema default (Go non-pointer + omitzero, Rust non-Option + skip_serializing_if) and `optional` otherwise.
  Types Rust sends (response and both-direction): `required` when the schema requires the member and it is not nullable, else `optional`.

  required  TypeScript `x: T`, Python dataclass member without default, C# non-nullable `T`, Java getter annotated @NonNull/@NotNull,
            Go non-pointer without omit tag, Rust non-Option without skip_serializing_if
  optional  TypeScript `?:`, Python `= None` / TypedDict member, C# `T?`, Java unannotated boxed, Go pointer, Rust `Option`
  plain     Go non-pointer + omit tag, Rust non-Option + skip_serializing_if (Python, TypeScript, C#, Java render plain as optional)

`nullable` is compared where the language writes it apart from optional: TypeScript (`| null`) and Python (`| None` on a required member).
A request member renders `plain` only when Rust either reads its empty value exactly as absence, or refuses it while absence permits
nothing the empty value would not; it renders `optional` when the empty value is valid with another meaning, or when absence permits
more than the empty value would. The schema declares both of the other cases (`x-ish-empty-is-a-value`: the empty value is sent; for a
refused empty value of a `plain` member, `x-ish-empty-is-refused`), and ish-core's plain_members_tests holds Rust to it. A list or map
of the first kind stays `plain` in the description, because its empty value can be told from an unset one; Rust's is an `Option`.

There is no allowlist and no baseline.

Also checked, from the same `render` flags: the class members (`classes[X].members[]`, non-host, non-positional: a positional member is a
constructor parameter, checked by the signature gates) in Go, TypeScript, C#, Java and Rust (Python's class members are the
`Unpack[types.<Class>CreateRequest]` options type, covered by the type scan), and in C# the positional parameters (`render: required`:
no default) and option parameters (`T? x = null`) of every public method. Go, Java, Rust, TypeScript and Python take a method's options as
the request type, which the type scan covers.

The read-only members of a class (`properties`, `close_properties`, `shadowed_properties`: what Rust answered when the object was opened or
closed) must exist in every SDK: a described one that an emitter leaves out fails here.

Scanned: the generated type sources of the six SDKs (sdks/typescript/src/types.ts, sdks/python/src/ish/types.py,
sdks/go/ish/types/types.go, sdks/csharp/ish/Types.g.cs, sdks/java/.../types/*.java, crates/ish-harness/src/types.rs). Class and value
members (classes[X].members) are not scanned here.

Usage: check_member_optionality.py [--json FILE] [--list N]    Exit 1 on any difference, 2 when a generated source is missing.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from collections import Counter
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SDKS = ("python", "typescript", "go", "csharp", "java", "rust")
NO_PLAIN = {"python", "typescript", "csharp", "java"}


def wanted(state: str, sdk: str, empty_is_a_value: bool) -> str:
    """How an SDK renders a member of this state: four have no plain members, and an unset list or map of Rust is an empty one, so Rust's is
    optional where the core tells the two apart (`empty_is_a_value`)."""
    return "optional" if state == "plain" and (sdk in NO_PLAIN or (sdk == "rust" and empty_is_a_value)) else state


def empty_values(api: dict) -> set[tuple[str, str]]:
    """(type or class, wire key) of every member whose empty list or map is a value that differs from an absent one."""
    owners = [(n, t.get("fields") or []) for n, t in api["types"].items()] + [(n, c["members"]) for n, c in api["classes"].items()]
    return {(name, m["key"]) for name, members in owners for m in members if m.get("empty_is_a_value")}


# Every generated source file of each SDK (enumerated, not a hand-picked subset): types live in several files per emitter.
GENERATED = {
    "python": ("sdks/python/src/ish", ["*.py"]),
    "typescript": ("sdks/typescript/src", ["*.ts"]),
    "go": ("sdks/go/ish", ["*.go", "types/*.go"]),
    "csharp": ("sdks/csharp/ish", ["*.g.cs"]),
    "java": ("sdks/java/src/main/java/io/github/ishharness", ["*.java", "types/*.java"]),
    "rust": ("crates/ish-harness/src", ["*.rs"]),
}


def generated_files(sdk: str) -> list[Path]:
    root, pats = GENERATED[sdk]
    files: set[Path] = set()
    for pat in pats:
        files |= {p for p in (ROOT / root).glob(pat) if p.is_file() and not p.name.endswith(("_test.go", "_tests.rs"))}
    return sorted(files)


def all_text(sdk: str) -> str:
    return "\n".join(p.read_text(encoding="utf-8") for p in generated_files(sdk))


def expected_states(api: dict) -> dict[tuple[str, str], tuple[str, bool]]:
    out = {}
    for name, t in api["types"].items():
        if t["kind"] != "struct" or not t.get("public", True):
            continue  # a non-public type is checked by check_non_public: no SDK may expose it
        for f in t["fields"]:
            if not f.get("key") or f.get("host"):
                continue
            out[(name, f["key"])] = (f["render"], bool(f["nullable"]))
    return out


def member_names(api: dict) -> dict[tuple[str, str], str]:
    """(type, wire key) -> the member's name, only where the wire key is ANOTHER member's name. Rust declares a field under the member's name
    and renames it to the wire key for serde, so `subagent_definitions` (sent as `subagents`) beside the host list `subagents` must be found
    by its name; looking it up by its key would read the host list's field. Everywhere else the key finds the member."""
    out = {}
    for name, t in api["types"].items():
        if t["kind"] != "struct":
            continue
        taken = {f["name"] for f in t["fields"]}
        out.update({(name, f["key"]): f["name"] for f in t["fields"] if f.get("key") and not f.get("host") and f["key"] != f["name"] and f["key"] in taken})
    return out


def class_member_names(api: dict) -> dict[tuple[str, str], str]:
    """The same for the members of a class: (class, wire key) -> name where the key is another member's name."""
    out = {}
    for cname, c in api["classes"].items():
        taken = {m["name"] for m in c["members"]}
        out.update({(cname, m["key"]): m["name"] for m in c["members"] if m.get("key") and not m.get("host") and m["key"] != m["name"] and m["key"] in taken})
    return out


def lives_elsewhere(api: dict, tname: str, key: str) -> str | None:
    """A member the type source does not carry is rendered where the request is sent: as a positional parameter or option of a
    call, or as a member of the class the request creates. Returns where, or None. (Positional order and own-handle filling are
    verified in check_positional; class members in the class-member scan.)"""
    for cname, cls in api["classes"].items():
        if cls["internal"]:
            continue
        cr = cls.get("creator") or {}
        if cr.get("request") == tname and any(m.get("key") == key or m.get("wire_parent") == key for m in cls["members"]):
            return f"member of class {cname}"
        for me in cls["methods"]:
            if me.get("request") != tname:
                continue
            if (me.get("call") or {}).get("handle_field") == key:
                return f"handle held by {cname}"
            if any(m.get("key") == key or m.get("name") == key for m in cls["members"]):
                return f"member of class {cname} (carried into {cname}.{me['name']})"
            if any(o.get("wire_parent") == key for o in me["options"]["members"]):
                return f"flattened options of {cname}.{me['name']}"
            for p in [*me["params"], *me["options"]["members"], *me["options"]["host"]]:
                if p.get("key") == key or p.get("name") == key:
                    return f"parameter or option of {cname}.{me['name']}"
    return None


def carried_by(api: dict, tname: str, key: str) -> list[str]:
    """The methods (`Class.method`) that do not take request member `key` because their class holds it (api.json methods[].carried, contract
    section 24). A carried member is neither a parameter nor an option of the method, and stays a member of the request type."""
    return [f"{cname}.{me['name']}" for cname, cls in api["classes"].items() for me in [*cls["methods"], *cls.get("internal_methods", [])]
            if me.get("request") == tname and any(c["key"] == key for c in me.get("carried", []))]


def absent_kind(api: dict, tname: str, key: str) -> str:
    """Why api.json lists a member the generated source does not render (for the report; every one still fails the gate)."""
    t = api["types"][tname]
    fl = next((f for f in t["fields"] if f.get("key") == key), {})
    if carried_by(api, tname, key):
        return "not rendered (carried member left out of the type: the class holds it, the request type still declares it)"
    if key in t.get("required_order", []):
        return "not rendered (positional member left out of the type)"
    if fl.get("handle") or re.search(r"handles?$|registered_handlers", key):
        return "not rendered (handle member left out of the type)"
    if not t.get("public", True):
        return "not rendered (non-public type)"
    return "not rendered"


def snake(s: str) -> str:
    s = s.lstrip("@").rstrip("_")
    return re.sub(r"(?<!^)(?=[A-Z])", "_", s).lower()


def scan_typescript() -> dict:
    path = ROOT / "sdks/typescript/src/types.ts"
    res = {}
    for m in re.finditer(r"export interface (\w+)(?:<[^>]*>)? \{(.*?)\n\}", all_text("typescript"), re.S):
        for fm in re.finditer(r"^  (\w+)(\?)?: ([^;\n]+);", m.group(2), re.M):
            res[(m.group(1), fm.group(1))] = ("optional" if fm.group(2) else "required", "| null" in fm.group(3) or fm.group(3).strip() == "null")
    return res


def scan_python() -> dict:
    res = {}
    src = all_text("python")
    for m in re.finditer(r"^class (\w+)([^\n]*):\n(.*?)(?=^\S)", src + "\nx", re.S | re.M):
        typed_dict = "TypedDict" in m.group(2)
        for fm in re.finditer(r"^    (\w+): ([^\n=]+?)( = [^\n]+)?$", m.group(3), re.M):
            ann = fm.group(2)
            if typed_dict:  # total=False: a member is required only when written Required[...]
                state = "required" if ann.startswith("Required[") else "optional"
            else:  # dataclass: a member without a default is required
                has_default = bool(fm.group(3)) and not re.fullmatch(r" = field\((?!.*\bdefault(?:_factory)?=).*\)", fm.group(3))
                state = "optional" if has_default else "required"
            # the wire name: field(metadata={"key": ...}) names a keyword-escaped member (class_ -> class)
            km = re.search(r'metadata=\{"key": "([^"]+)"\}', fm.group(3) or "")
            res[(m.group(1), km.group(1) if km else fm.group(1))] = (state, "None" in ann)
    # functional TypedDicts (members that are Python keywords): X = TypedDict("X", {"not": "Condition | None"}, total=False)
    for m in re.finditer(r'^(\w+) = TypedDict\("\w+", \{(.*?)\}(, total=False)?\)', src, re.S | re.M):
        for fm in re.finditer(r'^\s+"(\w+)": ("(?:[^"\\]|\\.)*"|[^\n]+?),?$', m.group(2), re.M):
            ann = fm.group(2).strip('"')
            required = not m.group(3) or ann.startswith("Required[")
            res[(m.group(1), fm.group(1))] = ("required" if required else "optional", "None" in ann)
    return res


def scan_go() -> dict:
    path = ROOT / "sdks/go/ish/types/types.go"
    res = {}
    for m in re.finditer(r"^type (\w+) struct \{(.*?)^\}", all_text("go"), re.S | re.M):
        for fm in re.finditer(r"^\s+\w+\s+(\S+)\s+`json:\"(\w+)(,omitzero|,omitempty)?\"`", m.group(2), re.M):
            ty, key, omit = fm.groups()
            pointer = ty.startswith("*")
            state = "required" if not omit else ("optional" if pointer else "plain")
            res[(m.group(1), key)] = (state, pointer and not omit)
    return res


def scan_csharp() -> dict:
    path = ROOT / "sdks/csharp/ish/Types.g.cs"
    res = {}
    for m in re.finditer(r"^public sealed record (\w+)[^\n{]*\n\{(.*?)^\}", all_text("csharp"), re.S | re.M):
        for fm in re.finditer(r'\[JsonPropertyName\("(\w+)"\)\]\s*\n\s*public ([^\n]+?) \w+ \{ get; set; \}', m.group(2)):
            res[(m.group(1), fm.group(1))] = ("optional" if fm.group(2).endswith("?") else "required", False)
    return res


def scan_java() -> dict:
    res = {}
    for path in generated_files("java"):
        src = path.read_text(encoding="utf-8")
        cls = re.search(r"public (?:final )?class (\w+)", src)
        if not cls or cls.group(1) != path.stem:
            continue
        for fm in re.finditer(r"^  private ([\w<>\[\], ?.]+) (\w+);$", src, re.M):
            getter = re.search(r"((?:^  @[^\n]*\n)*)^  public [^\n(]+ get" + fm.group(2)[:1].upper() + re.escape(fm.group(2)[1:]) + r"\(\)", src, re.M)
            annotated = bool(getter and re.search(r"@\w*(?:NonNull|NotNull|Nonnull)\b", getter.group(1)))
            res[(path.stem, snake(fm.group(2)))] = ("required" if annotated else "optional", False)
    return res


def scan_rust() -> dict:
    src = all_text("rust")
    wire = {}
    for m in re.finditer(r"^struct (\w+)Wire \{(.*?)^\}", src, re.S | re.M):
        for fm in re.finditer(r"#\[serde\(((?:[^\]])*?)\)\]\s*(?:r#)?(\w+): ", m.group(2), re.S):
            rename = re.search(r'rename = "(\w+)"', fm.group(1))
            if rename:
                # keyed by the FIELD's name, which is the member's name: its wire key may be another member's name
                wire[(m.group(1), fm.group(2))] = "skip_serializing_if" in fm.group(1)
    res = {}
    for m in re.finditer(r"^pub struct (\w+) \{(.*?)^\}", src, re.S | re.M):
        for fm in re.finditer(r"^    pub (?:r#)?(\w+): ([^,\n]+),", m.group(2), re.M):
            key, ty = fm.group(1), fm.group(2)
            if ty.startswith("crate::"):
                continue
            if ty.startswith("Option<"):
                state = "optional"
            else:
                state = "plain" if wire.get((m.group(1), key)) else "required"
            res[(m.group(1), key)] = (state, False)
    return res


def class_expected(api: dict) -> dict:
    out = {}
    for cname, c in api["classes"].items():
        if c["internal"]:
            continue
        for m in c["members"]:
            if m.get("host") or m.get("positional") or not m.get("key") or m.get("render") == "filled":
                continue
            out[(cname, m["key"], m["name"])] = m["render"]
    return out


def _eager_handle(c: dict) -> bool:
    """A handle a caller constructs directly: built eagerly by its constructor, which takes the required members then its options value."""
    return c.get("kind") == "handle" and bool(c.get("constructible")) and (c.get("creator") or {}).get("kind") in ("operation", "entry")


_API = json.loads((ROOT / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))
EAGER_OPTIONS = {n + ("OptionsInit" if n + "Options" in _API["types"] else "Options"): n for n, c in _API["classes"].items()
                 if _eager_handle(c) and any(not m.get("positional") for m in c.get("members", []))}


def scan_class_members() -> dict[str, dict]:
    res: dict[str, dict] = {s: {} for s in ("typescript", "go", "csharp", "java", "rust")}
    # Go: struct <Class> with json tags
    go = all_text("go")
    for m in re.finditer(r"^type (\w+) struct \{(.*?)^\}", go, re.S | re.M):
        for fm in re.finditer(r"^\s+\w+\s+(\S+)\s+`json:\"(\w+)(,omitzero|,omitempty)?\"`", m.group(2), re.M):
            ty, key, omit = fm.groups()
            res["go"][(m.group(1), key)] = "required" if not omit else ("optional" if ty.startswith("*") else "plain")
    for m in re.finditer(r"^type (\w+) struct \{(.*?)^\}", go, re.S | re.M):
        for fm in re.finditer(r"^\s+(\w+)\s+(?:\[\])?(?:\*|core\.)(\w+)\s+`json:\"-\"`", m.group(2), re.M):
            res["go"][(m.group(1), snake(fm.group(1)))] = "optional"
    # TypeScript: `private readonly m: { a?: T; b: U; };`
    ts = all_text("typescript")
    for m in re.finditer(r"^export class (\w+)[^\n]*\{\n(.*?)^\}", ts, re.S | re.M):
        mm = re.search(r"private readonly m: \{(.*)\};$", m.group(2), re.M)
        if mm:
            for fm in re.finditer(r"(?:^\s*|;\s+)(\w+)(\?)?: ", mm.group(1)):
                res["typescript"][(m.group(1), fm.group(1))] = "optional" if fm.group(2) else "required"
    for m in re.finditer(r"^export class (\w+)[^\n]*\{\n(.*?)^\}", ts, re.S | re.M):
        for fm in re.finditer(r"^  (\w+)(\?)?: ", m.group(2), re.M):
            res["typescript"].setdefault((m.group(1), fm.group(1)), "optional" if fm.group(2) else "required")
    # C#: constructor parameters (without a default = required)
    cs = all_text("csharp")
    for m in re.finditer(r"public sealed class (\w+)[^\n]*\n\{(.*?)^\}", cs, re.S | re.M):
        ctor = re.search(r"^    public " + m.group(1) + r"\(([^)]*)\)", m.group(2), re.M)
        if ctor:
            for part in re.split(r",\s*(?![^<]*>)", ctor.group(1)):
                pm = re.match(r"\s*(.+?)\s+@?(\w+)(\s*=\s*.+)?$", part)  # `@namespace`: a C# keyword escaped as an identifier
                if pm:
                    res["csharp"][(m.group(1), snake(pm.group(2)))] = "required" if not pm.group(3) else ("optional" if pm.group(1).endswith("?") else "plain")
    for m in re.finditer(r"public (?:sealed )?(?:class|record) (\w+)[^\n]*\n\{(.*?)^\}", cs, re.S | re.M):
        for fm in re.finditer(r"^    public ([^\n(=]+?) (\w+) \{ get; (?:set|init); \}", m.group(2), re.M):
            res["csharp"].setdefault((m.group(1), snake(fm.group(2))), "optional" if fm.group(1).endswith("?") else "required")
    # Java: boxed fields (primitive = required)
    for path in generated_files("java"):
        src = path.read_text(encoding="utf-8")
        cls = re.search(r"public (?:final )?class (\w+)", src)
        if cls and cls.group(1) == path.stem:
            for fm in re.finditer(r"^  private ([\w<>\[\], ?.]+) (\w+);$", src, re.M):
                res["java"][(path.stem, snake(fm.group(2)))] = "required" if fm.group(1) in {"int", "long", "double", "boolean"} else "optional"
    # Rust: pub struct <Class> in classes.rs: Option = optional, other = plain
    # an eager handle holds none of its members: they are the fields of its `<Type>Options` (`<Type>OptionsInit` where that is a schema type)
    rs = all_text("rust")
    for m in re.finditer(r"^pub struct (\w+) \{(.*?)^\}", rs, re.S | re.M):
        owner = EAGER_OPTIONS.get(m.group(1), m.group(1))
        for fm in re.finditer(r"^    pub (?:r#)?(\w+): ([^,\n]+),", m.group(2), re.M):
            res["rust"][(owner, fm.group(1))] = "optional" if fm.group(2).startswith("Option<") else "plain"
    return res


def csharp_methods(api: dict) -> tuple[Counter, list]:
    """C# method signatures: positional params (render required) have no default; options (render optional/plain) are `T? x = null`."""
    cs = all_text("csharp")
    sigs: dict[tuple[str, str], str] = {}
    for m in re.finditer(r"public (?:sealed |static |abstract )*(?:partial )?(?:class|record) (\w+)[^\n]*\n\{(.*?)^\}", cs, re.S | re.M):
        for sm in re.finditer(r"^    public (?:static )?(?:async )?[^\n(]+? (\w+)\(([^)\n]*)\)\s*(?:=> [^\n]+)?$", m.group(2), re.M):
            sigs.setdefault((m.group(1), sm.group(1)), sm.group(2))
    c: Counter = Counter()
    bad = []
    for cname, cls in api["classes"].items():
        if cls["internal"]:
            continue
        for me in cls["methods"]:
            pascal_name = "".join(w[:1].upper() + w[1:] for w in me["name"].split("_"))
            sig = sigs.get((cname, pascal_name))
            if sig is None:
                c["method_not_found"] += 1
                bad.append((f"{cname}.{me['name']}", "method not found", "a public method named for it", "no such method"))
                continue
            params = {}
            for part in re.split(r",\s*(?![^<]*>)", sig):
                pm = re.match(r"\s*(.+?)\s+(\w+)(\s*=\s*.+)?$", part)
                if pm:
                    params[snake(pm.group(2))] = (pm.group(1), bool(pm.group(3)))
            for p in me["params"]:
                got = params.get(p["name"])
                if got is None:
                    continue
                c["compared"] += 1
                if got[1]:
                    c["required->optional"] += 1
                    bad.append((f"{cname}.{me['name']}", p["name"], "required", "optional"))
            for cm in me.get("carried", []):
                if cm["key"] in params:
                    bad.append((f"{cname}.{me['name']}", "carried", f"held by the class ({cm['member']})", f"parameter {cm['key']}"))
            for o in [*me["options"]["members"], *me["options"]["host"]]:
                got = params.get(o["name"])
                if got is None:
                    continue
                c["compared"] += 1
                if not got[1]:
                    c["optional->required"] += 1
                    bad.append((f"{cname}.{me['name']}", o["name"], "optional", "required"))
    return c, bad


# ---- positional parameters, handle members and non-public types, checked where they live -----------------------------------------

def split_params(text: str) -> list[str]:
    out, depth, cur = [], 0, ""
    for ch in text:
        if ch in "<([{":
            depth += 1
        elif ch in ">)]}":
            depth -= 1 if not (ch == ">" and cur.endswith(("-", "="))) else 0
        if ch == "," and depth == 0:
            out.append(cur.strip())
            cur = ""
        else:
            cur += ch
    if cur.strip():
        out.append(cur.strip())
    return out


PARSE_FAILURES: list[tuple[str, str, str]] = []  # (sdk, where, text): a parameter the scanner could not read is a finding, never a crash or a skip


def param_name(sdk: str, where: str, part: str) -> str | None:
    """The name a parameter declaration starts with; None (and a recorded finding) when it does not start with one."""
    m = re.match(r"\w+", part)
    if m is None:
        PARSE_FAILURES.append((sdk, where, part))
        return None
    return m.group(0)


RETS: dict[tuple, str] = {}  # (sdk, class, method) -> the declared return type text, filled by the signature scanners
PAREN = r"((?:[^()]|\((?:[^()]|\([^()]*\))*\))*)"


def _py(src: str) -> dict:
    res: dict[tuple[str, str], list[str]] = {}
    for m in re.finditer(r"^class (\w+)[^\n]*:\n(.*?)(?=^class |\Z)", src, re.S | re.M):
        for fm in re.finditer(r"^    (?:async )?def (\w+)\(" + PAREN + r"\)(?:\s*->\s*([^:\n]+))?:", m.group(2), re.M):
            RETS.setdefault(("python", m.group(1), fm.group(1)), (fm.group(3) or "").strip())
            names = []
            for part in split_params(fm.group(2)):
                if part.startswith("*"):
                    break
                if part in ("self", "cls", "/"):  # `/` ends the positional-only members: it is the marker, not a parameter
                    continue
                n = param_name("python", f"{m.group(1)}.{fm.group(1)}", part)
                if n is not None:
                    names.append(n)
            res.setdefault((m.group(1), fm.group(1)), names)
    return res


def _py_dataclass_ctors(src: str, res: dict) -> None:
    for m in re.finditer(r"^class (\w+)[^\n]*:\n(.*?)(?=^class |\Z)", src, re.S | re.M):
        fields = re.findall(r"^    (\w+): [^\n=]+(?: = [^\n]+)?$", m.group(2), re.M)
        if fields and (m.group(1), "__init__") not in res:
            res[(m.group(1), "__init__")] = fields


def _ts(src: str) -> dict:
    res: dict = {}
    for m in re.finditer(r"^export (?:abstract )?class (\w+)[^\n]*\{\n(.*?)(?=^\}\n)", src, re.S | re.M):
        for fm in re.finditer(r"^  (?:static )?(?:async )?(\w+)\(" + PAREN + r"\)(?:: ([^\n{]+))? \{", m.group(2), re.M):
            RETS.setdefault(("typescript", m.group(1), snake(fm.group(1))), (fm.group(3) or "").strip())
            names = []
            for part in split_params(fm.group(2)):
                n = param_name("typescript", f"{m.group(1)}.{fm.group(1)}", part)
                if n is None:
                    continue
                if n in ("options", "opts"):
                    break
                names.append(n)
            res.setdefault((m.group(1), snake(fm.group(1))), names)
    return res


def _go(src: str) -> dict:
    res: dict = {}
    for fm in re.finditer(r"^func (?:\(\w+ \*?(\w+)\) )?(\w+)\(" + PAREN + r"\)([^\n{]*)\{", src, re.M):
        cls, name, params, ret = fm.groups()
        rm = re.search(r"\(result (.+?), err error\)", ret)
        RETS.setdefault(("go", cls or "", snake(name)), rm.group(1) if rm else ("" if "err error" in ret or ret.strip() == "error" else ret.strip()))
        names, pending = [], []
        for part in split_params(params):
            toks = part.split(None, 1)
            if len(toks) == 1:
                pending.append(toks[0])
                continue
            if toks[0] in ("opts", "options") or toks[1].startswith("..."):
                break
            names += pending + [toks[0]]
            pending = []
        key_cls = cls or ""
        res.setdefault((key_cls, snake(name)), names)
    return res


def _cs(src: str) -> dict:
    res: dict = {}
    for m in re.finditer(r"public (?:sealed |static )*(?:partial )?(?:class|record) (\w+)[^\n]*\n\{(.*?)^\}", src, re.S | re.M):
        for fm in re.finditer(r"^    public (?:static )?(?:async )?(?:([^\n(=]+?) )?(\w+)\(([^\n]*?)\)\s*(?:=> [^\n]+)?$", m.group(2), re.M):
            RETS.setdefault(("csharp", m.group(1), snake(fm.group(2))), (fm.group(1) or "").strip())
            names = []
            for part in split_params(fm.group(3)):
                if "=" in part:
                    break
                names.append(part.split()[-1])
            res.setdefault((m.group(1), snake(fm.group(2))), [snake(n) for n in names])
    return res


def _java(root: Path) -> dict:
    res: dict = {}
    for path in generated_files("java"):
        src = path.read_text(encoding="utf-8")
        for fm in re.finditer(r"^  public (?:static )?(?:<[^>]+> )?(?:([\w<>\[\], ?.]+) )?(\w+)\(" + PAREN + r"\)\s*(?:throws [\w, ]+)?\{", src, re.M):
            names = [part.split()[-1] for part in split_params(fm.group(3))]
            if names[-1:] == ["options"]:
                names = names[:-1]  # the options value (a constructor's `<Type>Options`, a method's request) is not a positional member
            key = (path.stem, snake(fm.group(2)))
            RETS.setdefault(("java", path.stem, snake(fm.group(2))), (fm.group(1) or "").strip())
            if key not in res or len(names) < len(res[key]):
                res[key] = names
    return res


def _rs(src: str) -> dict:
    res: dict = {}
    cls = None
    for line_m in re.finditer(r"^(impl(?:<[^>]*>)? (?:\w+ for )?(\w+)[^\n]*\{)$|^    pub (?:async )?fn (\w+)(?:<[^>]*>)?\(" + PAREN + r"\)(?:\s*->\s*([^{\n]+))?", src, re.M):
        if line_m.group(2):
            cls = line_m.group(2)
            continue
        names = []
        for part in split_params(line_m.group(4) or ""):
            if part in ("&self", "self", "&mut self", "mut self"):
                continue
            n = part.split(":")[0].replace("mut ", "").strip()
            if n in ("options", "opts"):
                break
            names.append(n)
        RETS.setdefault(("rust", cls, line_m.group(3)), (line_m.group(5) or "").strip())
        res.setdefault((cls, line_m.group(3)), names)
    return res


def py_table() -> dict:
    res: dict = {}
    for fpath in generated_files("python"):
        t = fpath.read_text(encoding="utf-8")
        for k, v in _py(t).items():
            res.setdefault(k, v)
        _py_dataclass_ctors(t, res)
    return res


def scan_signatures() -> dict[str, dict]:
    j = ROOT / "sdks/java/src/main/java/io/github/ishharness"
    return {
        "python": py_table(),
        "typescript": _ts(all_text("typescript")),
        "go": _go(all_text("go")),
        "csharp": _cs(all_text("csharp")),
        "java": _java(j),
        "rust": _rs(all_text("rust")),
    }


CTOR = {"python": "__init__", "typescript": "constructor", "csharp": None, "java": None, "go": "new", "rust": "new"}


def norm(n: str) -> str:
    n = re.sub(r"[_@]", "", n.lower())
    return n[:-5] if n.endswith("value") and len(n) > 5 else n


def check_positional(api: dict) -> dict[str, list[tuple]]:
    sigs = scan_signatures()
    out: dict[str, list[tuple]] = {s: [] for s in SDKS}
    for sdk in SDKS:
        table = sigs[sdk]
        for cname, cls in api["classes"].items():
            if cls["internal"]:
                continue
            for me in cls["methods"]:
                want = [p["name"] for p in me["params"]]
                key = (cname, snake(me["name"]))
                got = table.get(key)
                if got is None and sdk == "go":
                    got = table.get((cname[:1].lower() + cname[1:], snake(me["name"])))
                    if got is None:
                        for (kc, kn), kv in table.items():
                            if kc.lower() == cname.lower() and norm(kn) == norm(me["name"]):
                                got = kv
                                break
                if got is None and sdk == "go":
                    got = table.get(("", snake(cname + "_" + me["name"]))) or table.get(("", snake(cname) + "_" + me["name"]))
                if got is None:
                    out[sdk].append((f"{cname}.{me['name']}", "positional", want, "method not found"))
                    continue
                if [norm(n) for n in got] != [norm(n) for n in want]:
                    out[sdk].append((f"{cname}.{me['name']}", "positional", want, got))
                # carried members are held by the class: the method has no parameter for them
                for cm in me.get("carried", []):
                    if norm(cm["key"]) in [norm(n) for n in got]:
                        out[sdk].append((f"{cname}.{me['name']}", "carried", f"held by the class ({cm['member']})", f"parameter {cm['key']}"))
                # handle members are filled by the owning class: the method must not ask the caller for them
                req = api["types"].get(me.get("request") or "", {})
                own = (me.get("call") or {}).get("handle_field")
                if own and norm(own) in [norm(n) for n in got]:
                    out[sdk].append((f"{cname}.{me['name']}", "handle", "filled by the class", f"parameter {own}"))
            # constructors: positional members, in order (then the options value, which the scan of each language leaves out)
            pos = [m["name"] for m in cls["members"] if m.get("positional")]
            if sdk in ("csharp", "java"):
                # a function the class may do without is a defaulted parameter in C# and left out of the shorter Java constructor: neither is
                # in what these two scans read (the signature-parity gate holds that the function is still taken)
                pos = [m["name"] for m in cls["members"] if m.get("positional") and (m.get("required") or not m.get("host"))]
            if pos and cls.get("constructible", True) and (sdk != "go" or _eager_handle(cls)):  # a Go value class is a struct literal; a handle is `NewType(required..., opts)`
                if sdk == "csharp" or sdk == "java":
                    got = table.get((cname, snake(cname)))
                elif sdk == "go":
                    got = table.get(("", "new_" + snake(cname))) or table.get(("", snake("New" + cname)))
                elif sdk == "rust":
                    got = table.get((cname, "new"))
                else:
                    got = table.get((cname, CTOR[sdk]))
                if got is None:
                    out[sdk].append((f"{cname}.<constructor>", "positional", pos, "constructor not found"))
                elif [norm(n) for n in (got[:len(pos)] if sdk == "python" else got)] != [norm(n) for n in pos]:
                    out[sdk].append((f"{cname}.<constructor>", "positional", pos, got))
    return out


def result_form(sdk: str, ret: str, response: str | None) -> str:
    """void | whole (the response type itself) | other (a bare member, a class, a stream) from a declared return type."""
    r = ret.replace(" ", "")
    if r in ("", "None", "void", "Task", "()", "Result<(),Error>") or r.startswith(("Future[struct{}]",)):
        return "void"
    if response and re.search(r"\b" + re.escape(response) + r"\b", ret):
        return "whole"
    return "other"


def csharp_read_only(src: str) -> set[tuple[str, str]]:
    """The C# members written as an expression-bodied property (`public string? Path => ...`), which have no parameter list."""
    return {(m.group(1), snake(name)) for m in re.finditer(r"public (?:sealed )?(?:partial )?class (\w+)[^\n]*\n\{(.*?)^\}", src, re.S | re.M)
            for name in re.findall(r"^    public [^\n(=]+? (\w+) => ", m.group(2), re.M)}


def check_read_only(api: dict, sigs: dict[str, dict] | None = None, csharp: set | None = None) -> dict[str, list[tuple]]:
    """Every read-only member api.json describes on a public class is a member of that class in all six SDKs. A shadowed one (named like a
    member the caller sets) is read as `Get<Name>` in Go and `get<Name>` in Java, and is a property in C#."""
    sigs = scan_signatures() if sigs is None else sigs
    csharp = csharp_read_only(all_text("csharp")) if csharp is None else csharp
    out: dict[str, list[tuple]] = {s: [] for s in SDKS}
    for sdk in SDKS:
        have = {(cname, norm(name)) for cname, name in [*sigs[sdk], *(csharp if sdk == "csharp" else ())]}
        for cname, cls in api["classes"].items():
            if cls["internal"]:
                continue
            for kind in ("properties", "close_properties", "shadowed_properties"):
                prefix = "get_" if kind == "shadowed_properties" and sdk in ("go", "java") else ""
                out[sdk] += [(cname, p["name"], "a read-only member", "not rendered") for p in cls.get(kind, [])
                             if (cname, norm(prefix + p["name"])) not in have]
    return out


def check_result_forms(api: dict) -> dict[str, list[tuple]]:
    """Every method returns the same FORM in all six SDKs, as api.json says: ack -> void, whole -> the response type, bare/object -> a
    member or class (never the response type)."""
    check_positional(api)  # fills RETS
    out: dict[str, list[tuple]] = {s: [] for s in SDKS}
    for cname, cls in api["classes"].items():
        if cls["internal"]:
            continue
        for me in cls["methods"]:
            kind = me["result"]["kind"]
            resp = me.get("response")
            want = {"ack": "void", "whole": "whole" if resp else "other"}.get(kind, "other")  # a raw JSON response is just a value
            for sdk in SDKS:
                key = (sdk, cname, snake(me["name"]))
                if key not in RETS:
                    key = (sdk, cname[:1].lower() + cname[1:], snake(me["name"]))
                if key not in RETS:
                    continue  # reported as "method not found" by check_positional
                ret = RETS[key]
                if sdk == "rust":
                    m = re.match(r"Result<(.*),\s*Error>$", ret)
                    ret = m.group(1) if m else ret
                got = result_form(sdk, ret, resp)
                if got != want:
                    out[sdk].append((f"{cname}.{me['name']}", "result form", f"{want} ({kind})", f"{got}: {ret}"))
    return out


def check_one_render(api: dict) -> list[tuple]:
    """One member, one render: wherever a request member appears - the type's member, the class member of the class its request creates,
    and the option of a method that sends it - `render` is the same (a class-valued member, which turns a handle into an object, is the
    one deliberate difference and is skipped). A description that says two things makes the emitters disagree (mask_pii)."""
    out: list[tuple] = []
    for cname, cls in api["classes"].items():
        if cls["internal"]:
            continue
        cr = (cls.get("creator") or {}).get("request")
        for m in cls["members"]:
            if not cr or cr not in api["types"] or m.get("host") or m.get("handle"):
                continue
            f = next((x for x in api["types"][cr]["fields"] if x.get("key") == m.get("key")), None)
            if f and f["render"] != m["render"]:
                out.append((f"{cname}.{m['name']}", "one render", f"{cr}.{f['key']}: {f['render']}", f"class member: {m['render']}"))
        for me in cls["methods"]:
            rq = me.get("request")
            for o in me["options"]["members"]:
                if rq in api["types"] and not o.get("handle") and not o.get("host"):
                    f = next((x for x in api["types"][rq]["fields"] if x.get("key") == o.get("key")), None)
                    if f and f["render"] != o["render"]:
                        out.append((f"{cname}.{me['name']}({o['name']})", "one render", f"{rq}.{f['key']}: {f['render']}", f"option: {o['render']}"))
    return out


def exposed_types() -> dict[str, set[str]]:
    """Names each SDK declares as public API in its type sources."""
    R = ROOT
    res: dict[str, set[str]] = {}
    py = (R / "sdks/python/src/ish/types.py").read_text(encoding="utf-8")  # the module whose __all__ is the public type list
    allm = re.search(r"__all__ = \[(.*?)\]", py, re.S)
    res["python"] = set(re.findall(r'"(\w+)"', allm.group(1))) if allm else set()
    ts = all_text("typescript")
    res["typescript"] = {m.group(2) for m in re.finditer(r"(/\*\* @internal \*/\s*)?export (?:interface|type|class|enum) (\w+)", ts) if not m.group(1)}
    go = all_text("go")
    res["go"] = set(re.findall(r"^type ([A-Z]\w*) ", go, re.M))
    cs = all_text("csharp")
    res["csharp"] = set(re.findall(r"^public (?:sealed |abstract |static )*(?:partial )?(?:record|class|enum|interface) (\w+)", cs, re.M))
    res["java"] = {p.stem for p in generated_files("java")
                   if re.search(r"^public ", p.read_text(encoding="utf-8"), re.M)}
    rs = all_text("rust")
    res["rust"] = set(re.findall(r"^pub (?:struct|enum|type) (\w+)", rs, re.M))
    return res


def check_non_public(api: dict) -> dict[str, list[tuple]]:
    ex = exposed_types()
    hidden = [n for n, t in api["types"].items() if not t.get("public", True)]
    return {s: [(n, "non-public type", "internal or absent", "public") for n in hidden if n in ex[s]] for s in SDKS}



SCANNERS = {"python": scan_python, "typescript": scan_typescript, "go": scan_go, "csharp": scan_csharp, "java": scan_java, "rust": scan_rust}
SOURCES = {"python": "sdks/python/src/ish/types.py", "typescript": "sdks/typescript/src/types.ts", "go": "sdks/go/ish/types/types.go",
           "csharp": "sdks/csharp/ish/Types.g.cs", "java": "sdks/java/src/main/java/io/github/ishharness/types", "rust": "crates/ish-harness/src/types.rs"}


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--json")
    ap.add_argument("--list", type=int, default=5)
    args = ap.parse_args(argv)
    api = json.loads((ROOT / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))
    expected, empties = expected_states(api), empty_values(api)
    missing = [sdk for sdk in SDKS if not (ROOT / SOURCES[sdk]).exists()]
    if missing:
        print(f"generated sources missing for {missing}: run python3 sdks/generator/generate.py", file=sys.stderr)
        return 2
    findings: dict[str, list[tuple]] = {}
    counts: dict[str, Counter] = {}
    for sdk in SDKS:
        rendered = SCANNERS[sdk]()
        if not rendered:  # an existing but empty source (or an empty directory) read no member: that is not a pass
            print(f"{sdk}: {SOURCES[sdk]} exists but no member was read from it", file=sys.stderr)
            return 2
        c = Counter()
        bad = []
        names = member_names(api)
        for key, (state, nullable) in expected.items():
            got = (rendered.get((key[0], names[key])) if sdk == "rust" and key in names else None) or rendered.get(key) or rendered.get((key[0], snake(key[1])))
            if state == "filled":
                # SDK-filled (handle-derived): the SDK sends it from the class / registered functions; it must NOT be caller-facing
                if got is None:
                    c["filled_absent_ok"] += 1
                else:
                    c["filled_exposed"] += 1
                    bad.append((key[0], key[1], "not caller-facing (filled by the SDK)", "caller-facing " + got[0]))
                continue
            if got is None and lives_elsewhere(api, key[0], key[1]):
                c["rendered_elsewhere"] += 1
                continue
            if got is None:
                c["not_rendered"] += 1
                c["absent:" + absent_kind(api, key[0], key[1])[13:] ] += 1
                bad.append((key[0], key[1], "rendered", absent_kind(api, key[0], key[1])))
                continue
            c["compared"] += 1
            want = wanted(state, sdk, key in empties)
            if got[0] != want:
                c[f"{want}->{got[0]}"] += 1
                bad.append((key[0], key[1], want, got[0]))
            elif sdk in ("typescript", "python") and want == "required" and nullable != got[1]:
                c["nullable"] += 1
                bad.append((key[0], key[1], f"nullable={nullable}", f"nullable={got[1]}"))
        counts[sdk] = c
        findings[sdk] = bad
    # class members
    cexp = class_expected(api)
    crendered = scan_class_members()
    class_counts: dict[str, Counter] = {}
    cnames = class_member_names(api)
    for sdk, got_map in crendered.items():
        c = Counter()
        for (cname, key, name), state in cexp.items():
            got = (got_map.get((cname, name)) if sdk == "rust" and (cname, key) in cnames else None) or got_map.get((cname, key)) or got_map.get((cname, name))
            if got is None:
                c["not_rendered"] += 1
                findings[sdk].append((f"class {cname}", name, "rendered", "not rendered"))
                continue
            c["compared"] += 1
            want = wanted(state, sdk, (cname, key) in empties)
            if got != want:
                c[f"{want}->{got}"] += 1
                findings[sdk].append((f"class {cname}", name, want, got))
        class_counts[sdk] = c
    for sdk, bad in check_positional(api).items():
        findings[sdk] += bad
    for sdk, bad in check_read_only(api).items():
        findings[sdk] += bad
    one = check_one_render(api)
    for sdk in SDKS:
        findings[sdk] += one  # a description inconsistency is every SDK's finding: no emitter can render both
    for sdk, bad in check_result_forms(api).items():
        findings[sdk] += bad
    for sdk, bad in check_non_public(api).items():
        findings[sdk] += bad
    cs_counts, cs_bad = csharp_methods(api)
    findings["csharp"] += cs_bad
    for sdk, where, text in PARSE_FAILURES:
        findings[sdk].append((where, "parameter", "a parameter name the scanner can read", f"unparsed `{text}`"))
    total = sum(len(v) for v in findings.values())
    for sdk in SDKS:
        c = counts[sdk]
        print(f"{sdk}: {c['compared']} members compared, {len(findings[sdk])} differ, {c['not_rendered']} not rendered; "
              + ", ".join(f"{k}: {v}" for k, v in sorted(c.items()) if k not in ("compared", "not_rendered")))
        if sdk in class_counts:
            cc = class_counts[sdk]
            print(f"    class members: {cc['compared']} compared, {cc['not_rendered']} not rendered, "
                  + (", ".join(f"{k}: {v}" for k, v in sorted(cc.items()) if "->" in k) or "no difference"))
        if sdk == "csharp":
            print(f"    method params/options: {cs_counts['compared']} compared, {cs_counts['method_not_found']} methods not found, "
                  + (", ".join(f"{k}: {v}" for k, v in sorted(cs_counts.items()) if "->" in k) or "no difference"))
        for t, k, want, got in findings[sdk][: args.list]:
            print(f"    {t}.{k}: expected {want}, rendered {got}")
    if args.json:
        Path(args.json).write_text(json.dumps(findings, indent=1), encoding="utf-8")
    if total:
        print(f"member optionality: {total} difference(s)", file=sys.stderr)
        return 1
    print("member optionality: all six SDKs render every member as api.json says")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
