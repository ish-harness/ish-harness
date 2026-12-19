#!/usr/bin/env python3
"""Parsers of the public API locks (sdks/generator/api/<sdk>.txt, written by sdks/generator/api_lock.py).

One line of a lock is one public declaration of an SDK. This module only parses a line into a `Decl` (owner, name, kind,
parameters, result, bases); it applies no normalisation. sdk_signature_model.py builds the one canonical model from it, and
check_sdk_feature_parity.py and check_sdk_signature_parity.py compare the SDKs through that model.
"""

from __future__ import annotations

import ast
import json
import re
import sys
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
LOCKS = ROOT / "sdks/generator/api"
SDKS = ("python", "typescript", "go", "csharp", "java")


# ----------------------------------------------------------------------------------------------------------------------
# Declarations: one per lock line
# ----------------------------------------------------------------------------------------------------------------------


@dataclass
class Param:
    name: str
    type: str
    optional: bool = False


@dataclass
class Decl:
    sdk: str
    raw: str
    owner: str = ""  # declaring type ("" for a module-level declaration); a nested type's owner is its innermost type
    name: str = ""
    kind: str = ""  # type | ctor | method | field | const | function | enum-member | embedded | skip | ?
    params: list = field(default_factory=list)  # [Param]
    bases: list = field(default_factory=list)  # a type's base types
    generic_bases: list = field(default_factory=list)  # the base types with their type arguments (C#, Java)
    ret: str = ""
    is_async: bool = False
    static: bool = False
    type_kind: str = ""  # class | interface | record | enum | delegate | alias | func
    path: str = ""  # C#/Java: the full owner path of a nested declaration (Outer.Inner)
    module: str = ""  # Python: the declaring module
    default: str = ""  # Python: the default of a class-level field (optionality is read from the type, not from this)


def split_top(text: str, sep: str = ",") -> list[str]:
    out, depth, cur = [], 0, ""
    for i, ch in enumerate(text):
        if ch in "<([{":
            depth += 1
        elif ch in ">)]}" and not (ch == ">" and i and text[i - 1] == "="):
            depth -= 1
        if ch == sep and depth == 0:
            out.append(cur.strip())
            cur = ""
        else:
            cur += ch
    if cur.strip():
        out.append(cur.strip())
    return out


def close_paren(text: str, start: int) -> int:
    depth = 0
    for i in range(start, len(text)):
        if text[i] in "([{<":
            depth += 1
        elif text[i] in ")]}>":
            if text[i] == ">" and i and text[i - 1] == "=":
                continue
            depth -= 1
            if depth == 0:
                return i
    return len(text)


def last_name(dotted: str) -> str:
    return dotted.split(".")[-1]


# -- Python -------------------------------------------------------------------------------------------------------------


def parse_python(sdk: str, line: str) -> Decl:
    module, rest = line.split(": ", 1)
    d = Decl(sdk, line, module=module)
    m = re.match(r"^((?:@\S+ )*)(async def|def) (?:(\w+)\.)?(\w+)\((.*)\)(?: -> (.*))?$", rest)
    if m:
        decos = m.group(1).split()
        d.owner, d.name = m.group(3) or "", m.group(4)
        d.is_async = m.group(2) == "async def"
        d.static = any(x in ("@staticmethod", "@classmethod") for x in decos)
        d.ret = m.group(6) or ""
        args = ast.parse(f"def f({m.group(5)}): pass").body[0].args
        positional = [*args.posonlyargs, *args.args]
        defaults = [False] * (len(positional) - len(args.defaults)) + [True] * len(args.defaults)
        for a, has_default in zip(positional, defaults):
            if a.arg not in ("self", "cls"):
                d.params.append(Param(a.arg, ast.unparse(a.annotation) if a.annotation else "", has_default))
        for a, default in zip(args.kwonlyargs, args.kw_defaults):
            d.params.append(Param(a.arg, ast.unparse(a.annotation) if a.annotation else "", default is not None))
        if args.vararg:
            d.params.append(Param("*" + args.vararg.arg, ast.unparse(args.vararg.annotation) if args.vararg.annotation else "", True))
        if args.kwarg:
            d.params.append(Param("**" + args.kwarg.arg, "", True))
        if any(x == "@property" or x.endswith((".setter", ".getter", ".deleter")) for x in decos):
            d.kind, d.params = "field", []
        elif d.name == "__init__":
            d.kind = "ctor"
        else:
            d.kind = "method" if d.owner else "function"
        return d
    m = re.match(r"^(?:@\S+ )*class (\w+)\((.*)\)$", rest)
    if m:
        d.name, d.kind, d.type_kind = m.group(1), "type", "class"
        d.bases = [b.strip() for b in split_top(m.group(2)) if "=" not in b]
        if any(last_name(b) == "Protocol" for b in d.bases):
            d.type_kind = "interface"
        elif any(last_name(b) in ("Enum", "StrEnum", "IntEnum") for b in d.bases):
            d.type_kind = "enum"
        return d
    m = re.match(r"^(field|attribute) (\w+)\.(\w+)(?:: (.*?))?(?: = (.*))?$", rest)
    if m:
        d.owner, d.name, d.kind, d.ret = m.group(2), m.group(3), "field", m.group(4) or ""
        d.default = m.group(5) or ""
        return d
    m = re.match(r"^name (\w+)(?: = (.*))?$", rest)
    if m:
        d.name, d.kind, d.ret = m.group(1), "const", m.group(2) or ""
        return d
    m = re.match(r"^(__all__|export) (\w+)", rest)
    if m:
        d.kind, d.name = "skip", m.group(2)  # a re-export names a declaration of another module; the declaration is the feature
        d.ret = m.group(1)
        return d
    d.kind = "?"
    return d


# -- TypeScript ---------------------------------------------------------------------------------------------------------


def ts_params(text: str) -> list:
    out = []
    for p in split_top(text):
        m = re.match(r"^(\.\.\.)?(\w+)(\?)?\s*(?::\s*(.*?))?(\s*=(?!>)\s*.*)?$", p, re.S)
        if m:
            out.append(Param(("*" if m.group(1) else "") + m.group(2), m.group(4) or "", bool(m.group(3) or m.group(5) or m.group(1))))
        elif p.startswith("{"):
            out.append(Param("", p.split("}:", 1)[-1] if "}:" in p else p))
    return out


def parse_typescript(sdk: str, line: str) -> Decl:
    rest = line.split(": ", 1)[1]  # `index: ...` or `index.types: ...` (a declaration of the `types` / `errors` namespace)
    d = Decl(sdk, line)
    m = re.match(r"^export (?:declare )?(?:abstract )?(class|interface|type|function|const|enum|namespace) (\w+)(.*)$", rest)
    if m:
        k, d.name, tail = m.group(1), m.group(2), m.group(3)
        if k == "function":
            i = tail.index("(")
            j = close_paren(tail, i)
            d.kind, d.params, d.ret = "function", ts_params(tail[i + 1:j]), tail[j + 1:].lstrip(": ")
            return d
        if k == "const":
            d.kind, d.ret = "const", tail.lstrip(": ")
            return d
        d.kind = "type"
        d.type_kind = {"class": "class", "interface": "interface", "enum": "enum"}.get(k, "alias")
        if k == "type" and re.match(r"^\s*(<[^=]*>)?\s*=\s*\(.*=>", tail):
            d.type_kind = "func"
        bases = re.search(r"\b(?:extends|implements)\s+(.*)$", tail) if k in ("class", "interface") else None
        d.bases = [b.strip() for b in split_top(re.sub(r"\b(extends|implements)\b", ",", bases.group(1)))] if bases else []
        d.ret = tail
        return d
    m = re.match(r"^(\w+)\.((?:(?:static|readonly|get|set|abstract|protected|async|override) )*)"
                 r"(\[[^\]]*\]|\"[^\"]*\"|\w+)(\?)?(.*)$", rest)
    if m:
        d.owner, mods, name, tail = m.group(1), m.group(2), m.group(3), m.group(5).strip()
        d.static = "static" in mods
        if name in OBJECT_PROTOCOL["typescript"]:  # `[Symbol.iterator]`: the language's own protocol, filtered as one
            d.kind, d.name = "method", name
            return d
        if name.startswith("[") and not name.startswith("[Symbol."):  # `[extra: string]`: the open struct's index signature
            d.kind, d.name = "field", "extra"
            return d
        d.name = name.strip('"')
        if tail.startswith(("(", "<")):
            i = tail.index("(")
            j = close_paren(tail, i)
            d.params, d.ret = ts_params(tail[i + 1:j]), tail[j + 1:].lstrip(": ")
            if "get " in mods or "set " in mods:
                d.kind, d.params = "field", []
            elif d.name == "constructor":
                d.kind = "ctor"
            else:
                d.kind = "method"
            return d
        d.kind, d.ret = "field", tail.lstrip(": ")
        return d
    d.kind = "?"
    return d


# -- Go -----------------------------------------------------------------------------------------------------------------


def go_params(text: str) -> list:
    out, pending = [], []
    for p in split_top(text):
        bits = p.split(None, 1)
        if len(bits) == 1:
            pending.append(bits[0])
            continue
        name, typ = bits
        out.extend(Param(n, typ) for n in pending)
        pending = []
        out.append(Param(name, typ, typ.startswith("...")))
    out.extend(Param("", t) for t in pending)  # unnamed parameters
    return out


def parse_go(sdk: str, line: str) -> Decl:
    d = Decl(sdk, line)
    # 0.2.0 has three public packages: `ish` (the classes), `ish/types` (every request, response and enum) and `ish/errors`; a name is
    # one name whichever package declares it (the `ish` package aliases the top-level types), so the models read them as one.
    line = re.sub(r"^(\w+ (?:\(\*?)?)(?:types|errors)\.", r"\1ish.", line)
    m = re.match(r"^(?:func|type|field|method|embedded|const|var) (\w+)\.", line)
    if m and m.group(1) != "ish":
        d.kind = "?"  # a second public Go package
        return d
    m = re.match(r"^func ish\.(?:\(\*?(\w+)(?:\[[^\]]*\])?\) )?(\w+)(\[[^\]]*\])?\((.*)$", line)
    if m:
        d.owner, d.name = m.group(1) or "", m.group(2)
        body = "(" + m.group(4)
        j = close_paren(body, 0)
        d.params, d.ret = go_params(body[1:j]), body[j + 1:].strip()
        if not d.owner and d.name.startswith("New") and not d.name.endswith("Async") and len(d.name) > 3:
            d.kind, d.owner = "ctor", d.name[3:]
        else:
            d.kind = "method" if d.owner else "function"
        return d
    m = re.match(r"^type ish\.(\w+)(\[[^\]]*\])?\s*(.*)$", line)
    if m:
        d.name, d.kind, tail = m.group(1), "type", m.group(3)
        d.type_kind = "record" if tail.startswith("struct") else "interface" if tail.startswith("interface") else \
            "func" if tail.lstrip("= ").startswith("func") else "alias"
        d.ret = tail
        return d
    m = re.match(r"^(field|method) ish\.(\w+)\.(\w+)(.*)$", line)
    if m:
        d.owner, d.name = m.group(2), m.group(3)
        tail = m.group(4).strip()
        if m.group(1) == "method" and tail.startswith("("):
            j = close_paren(tail, 0)
            d.kind, d.params, d.ret = "method", go_params(tail[1:j]), tail[j + 1:].strip()
        else:
            d.kind, d.ret = "field", tail
        return d
    m = re.match(r"^embedded ish\.(\w+)\.\*?([\w.]+)", line)
    if m:
        d.owner, d.name, d.kind = m.group(1), last_name(m.group(2)), "embedded"
        return d
    m = re.match(r"^(const|var) ish\.(\w+)(.*)$", line)
    if m:
        d.name, d.kind, d.ret = m.group(2), "const", m.group(3).strip()
        return d
    d.kind = "?"
    return d


# -- C# and Java --------------------------------------------------------------------------------------------------------


def brace_params(text: str) -> list:
    out = []
    for p in split_top(text):
        p = re.sub(r"^(?:final |params |this |ref |out |in |scoped )+", "", p.strip())
        optional = "=" in p
        m = re.match(r"^(.*\S)\s+@?(\w+)$", p.split("=")[0].strip())  # C# escapes a keyword-named parameter: `@case` is `case`
        if m:
            out.append(Param(m.group(2), m.group(1), optional or m.group(1).endswith("...")))
    return out


TYPE_HEAD = re.compile(r"^(?:(?:public|protected|static|sealed|abstract|final|partial|readonly|unsafe|new|non-sealed)\s+)*"
                       r"(class|record|interface|enum|struct)\s+(\w+)")
MODIFIERS = re.compile(r"^(?:(?:public|protected|static|sealed|abstract|final|partial|readonly|unsafe|new|override|virtual|"
                       r"default|synchronized|const|required|implicit|explicit|extern|volatile|transient)\s+)+")


def parse_brace(sdk: str, line: str) -> Decl:
    where, rest = line.split(": ", 1)
    d = Decl(sdk, line)
    if sdk == "csharp":
        _, _, owner_path = where.partition("/")
    else:
        owner_path = where
    d.path = owner_path
    d.owner = last_name(owner_path) if owner_path else ""
    if rest.startswith("record-component "):
        m = re.match(r"^record-component (\w+): (.*)\s(\w+)$", rest)
        d.owner, d.name, d.kind, d.ret = m.group(1), m.group(3), "field", m.group(2)
        d.path = f"{owner_path}.{m.group(1)}" if owner_path and last_name(owner_path) != m.group(1) else m.group(1)
        return d
    if rest.startswith("enum-member "):
        d.name, d.kind = rest.split()[1], "enum-member"
        return d
    interface_member = rest.startswith("interface-member ")
    if interface_member:
        rest = "public " + rest[len("interface-member "):]
    d.static = bool(re.match(r"^(?:\w+\s+)*?static\s", rest)) or bool(re.match(r"^(?:\w+\s+)*?const\s", rest))
    m = TYPE_HEAD.match(rest)
    if m:
        d.name, d.kind = m.group(2), "type"
        d.type_kind = "record" if m.group(1) == "struct" else m.group(1)
        tail = rest[m.end():]
        if tail.startswith("<"):
            tail = tail[close_paren(tail, 0) + 1:]
        if tail.startswith("("):  # C# primary constructor
            tail = tail[close_paren(tail, 0) + 1:]
        if sdk == "java" and d.path == d.name:
            d.path = d.owner = ""  # a top-level Java type: its file is named after it
        bases = re.search(r"(?:\bextends\b|\bimplements\b|^\s*:)\s*(.*)$", tail)
        if bases:
            d.generic_bases = [b.strip() for b in split_top(re.sub(r"\b(extends|implements)\b", ",", re.sub(r"\(.*", "", bases.group(1)))) if b.strip()]
            d.bases = [re.sub(r"[<(].*", "", b).strip() for b in split_top(re.sub(r"\b(extends|implements)\b", ",", bases.group(1)))]
            d.bases = [b for b in d.bases if b]
        return d
    body = MODIFIERS.sub("", rest)
    if re.match(r"^(?:\S+\s+)?operator\b", body):
        d.name, d.kind = "operator", "method"  # a C# conversion or operator overload: the type's own protocol
        return d
    m = re.match(r"^delegate\s+(.*?)\s*(\w+)(<[^>]*>)?\((.*)\)$", body)
    if m:
        d.name, d.kind, d.type_kind, d.ret = m.group(2), "type", "delegate", m.group(1)
        d.params = brace_params(m.group(4))
        return d
    i = body.find("(")
    head = body[:i] if i >= 0 else body
    if i >= 0 and "{" not in head and "=" not in head:
        j = close_paren(body, i)
        bits = head.split()
        d.name = re.sub(r"<.*", "", bits[-1]) if bits else ""
        d.ret = " ".join(bits[:-1])
        d.params = brace_params(body[i + 1:j])
        d.kind = "ctor" if d.owner and d.name == d.owner and not d.ret else "method"
        return d
    decl = re.sub(r"\s*\{.*$", "", body.split("=")[0]).strip()
    m = re.match(r"^(.*\S)\s+(\w+)$", decl)
    if m:
        d.name, d.kind, d.ret = m.group(2), "field", m.group(1)
        return d
    d.kind = "?"
    return d


PARSERS = {"python": parse_python, "typescript": parse_typescript, "go": parse_go, "csharp": parse_brace, "java": parse_brace}


def load_decls(locks: Path) -> dict[str, list[Decl]]:
    out = {sdk: [PARSERS[sdk](sdk, line) for line in (locks / f"{sdk}.txt").read_text(encoding="utf-8").splitlines() if line.strip()]
           for sdk in SDKS}
    # A Python public name (`__all__`) whose declaration is not in the lock lives in a private module: its shape is unknown.
    declared = {d.name for d in out["python"] if d.kind in ("type", "function", "const")}
    for d in out["python"]:
        if d.kind == "skip" and d.ret == "__all__" and d.name not in declared:
            d.kind = "?"
    # A Python enum is a `Literal[...]` alias (`name A2aDispatchStatus = Literal['dispatched', ...]`): the type, and one constant per value.
    expanded: list[Decl] = []
    for d in out["python"]:
        values = re.findall(r"'([^']*)'|\"([^\"]*)\"", d.ret) if d.kind == "const" and not d.owner and d.ret.startswith("Literal[") else None
        if values is None:
            if d.kind == "const" and not d.owner and re.match(r"^[A-Z][a-z0-9]\w*$", d.name) and d.raw.split(": ", 1)[1].startswith("name "):
                d.kind, d.type_kind = "type", "alias"  # a CamelCase module name is a type alias (a union, a functional TypedDict), a constant is UPPER_CASE
            expanded.append(d)
            continue
        d.kind, d.type_kind, d.ret = "type", "enum", ""
        expanded.append(d)
        expanded += [Decl("python", d.raw, owner=d.name, name=a or b, kind="const") for a, b in values]
    out["python"] = expanded
    return out


def key(name: str) -> str:
    return re.sub(r"[^0-9a-z]", "", name.lower())


ASYNC_SUFFIX = re.compile(r"(?i)_?async$")
# The language's own object protocol: identity, string form, serialization hooks. Iteration, async iteration, release and
# a callable's `__call__` are decided features (streams, close, handlers) and are NOT filtered here.
OBJECT_PROTOCOL = {
    "python": {"__repr__", "__str__", "__eq__", "__ne__", "__hash__", "__slots__", "__post_init__", "__copy__",
               "__deepcopy__", "__reduce__", "__getattr__", "__setattr__", "__delattr__", "__dir__", "__init_subclass__",
               "__class_getitem__", "__bool__", "__match_args__"},
    "typescript": {"toJSON", "toString"},
    "go": {"MarshalJSON", "UnmarshalJSON", "String", "GoString", "Format"},
    "csharp": {"ToString", "Equals", "GetHashCode", "Deconstruct", "operator", "PrintMembers"},
    "java": {"equals", "hashCode", "toString"},
}
ENUM_PROTOCOL = {"java": {"value", "fromValue", "values"}}
GO_ERROR_PROTOCOL = {"Error", "Unwrap", "Is", "As"}
RELEASE = {"csharp": {"Dispose": "blocking", "DisposeAsync": "async"},
           "python": {"__enter__": "blocking", "__exit__": "blocking", "__aenter__": "async", "__aexit__": "async"}}


CANCELLATION_TYPE = re.compile(r"\b(AbortSignal|CancellationToken|Cancellation|context\.Context)\b")


def cancellation_param(sdk: str, p: Param) -> bool:
    """The native cancellation primitive, as a parameter or as a member of a request/options object, in any SDK."""
    t = p.type.replace(" ", "")
    if key(p.name) == "cancellationtoken":  # Rust's `cancellation_token` request member (a token id) is the native cancellation primitive
        return True
    if key(p.name) in ("signal", "token", "cancellation", "ctx") and (CANCELLATION_TYPE.search(t) or t in ("bigint", "Any")):
        return True
    if sdk == "python":
        return p.name == "cancellation" or "CancellationToken" in t
    if sdk == "typescript":
        return p.name in ("signal", "token") and ("AbortSignal" in t or "bigint" in t)
    if sdk == "go":
        return t == "context.Context"
    if sdk == "csharp":
        return t.rstrip("?") == "CancellationToken"
    return last_name(t) in ("Cancellation", "CancellationToken")
