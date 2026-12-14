#!/usr/bin/env python3
"""One feature set in every SDK: the Go, C#, Java, Python and TypeScript SDKs expose the same public features, each in
the same call forms and with the same options.

Input: the public API locks (sdks/generator/api/<sdk>.txt, written by sdks/generator/api_lock.py): one line per public
declaration, with its owner. Every declaration is normalised to a canonical feature by one deterministic rule set per
language (below); nothing in this gate names a particular symbol, and there is no per-SDK exception of any kind.

sdks/generator/surface/surface.json is the one canonical feature list (the authority every SDK is generated from): one
entry per feature with the object it lives on, its kind, its required forms and its options. `parity_id` is the
feature's normalised name below. Every SDK must realize exactly that list.

The gate fails when
  * a public declaration of an SDK cannot be parsed, or maps to no feature of surface.json, or has a form or option
    surface.json does not list (add it to surface.json and to every SDK, or remove it);
  * a feature of surface.json is missing in an SDK, lacks one of its forms, or lacks one of its options.
Each gap prints as `feature / sdk / what is missing`.

Canonical naming and forms (the only differences allowed between SDKs):
  * names compare case- and separator-insensitively: snake_case, camelCase, PascalCase and UPPER_SNAKE of one name are
    one name;
  * call forms: `blocking` and `async`. The async form is a trailing `Async` / `_async` or a Python `async def`;
  * handler forms: a member taking a host callback accepts a blocking handler, an async handler, or both. An async
    handler is a callback returning a Python awaitable, a TypeScript Promise, a Go Future or `Async...` type, a C#
    Task/ValueTask or `Async...` delegate, a Java CompletableFuture or `Async`/`...Async` interface. Python callables
    and TypeScript callbacks typed `T | Promise<T>` accept both. A form is present when the set of types the member's
    overloads (or its union parameter type) accept covers it: a callback type covers its declared subtypes and nested
    variants (Java `HostHandler.Async`), a handler table its element type and its Add overloads. A `<member>Async` taking
    an async handler and returning no future is the async-handler form of the blocking call. A request/options object
    parameter is its fields (below), so the handlers its callback fields (`<x>` and `<x>Async`) accept are the call's
    handler forms too, as if they were separate callback parameters;
  * native cancellation: Python `cancellation`, TypeScript `signal`/`token`, Go `context.Context`, C# `CancellationToken`
    and Java `Cancellation`/`CancellationToken` parameters (and such members of an options object) are the cancellation
    primitive, not options; the primitive's own types are not features;
  * construction: Python `__init__`, TypeScript `constructor`, Go `NewX`, C#/Java constructors (feature `<type>.new`);
    a value type (only fields) is built by the language's literal syntax, or in Java by its `Builder`;
  * release: C# `Dispose`/`DisposeAsync` and Python `__enter__`/`__exit__`/`__aenter__`/`__aexit__` are `close`;
  * the language's object protocol (serialization hooks, equality, hashing, string form, C# conversion and operator overloads, iteration (`__iter__`), a Python callable's `__call__`,
    `[Symbol.asyncIterator]`, `GetEnumerator`, `iterator`/`hasNext`, a Go `iter.Seq` method); a Java enum's value/fromValue/
    values; Go's Error/Unwrap/Is/As on an error type) belongs to the type, not to a feature of its own;
  * Go drops the package name from a type name (`ish.Client` is IshClient, `ish.Error` is IshError);
  * errors: `...Error` (Python, TypeScript, Go) and `...Exception` (C#, Java) are one error, when the type is an error
    (derives from the language's exception type, or has Go's Error()); a value type named `...Error` is a value type;
  * a C# interface is prefixed `I`;
  * Go enum values are package constants `<Enum><Value>`;
  * members are inherited: a member of a public base class, interface or Go embedded type is a member of the type;
  * a TypeScript index signature (and a C#/Go/Java `Extra` map) is the value type's `extra` member;
  * options: parameter names, except the cancellation primitive. A parameter typed as the client is the option
    `client`; the call's request object (a `request`/`options`/... parameter, or a `...Request`/`...Options`/`...Input`
    type, through Optional and type aliases; a TypeScript inline object type) stands for its fields, and a `request`
    field of it for that request's fields, so a request object and separate arguments are one option set; a method's
    `handle` field is filled by an object that has a handle, and a storage connector's `connector_query`/`connector_scan` fields
    by what the connector implements. An untyped map parameter (Mapping, JsonObject, JsonNode,
    map[string]any) carries every option (counted apart, as a typing difference). Overloads of one member are one feature;
  * a fluent setter (one argument, returns its own object) is the field of that name where another SDK has the field
    or the object is a value type, otherwise a member taking that option; an `extra()` accessor is the `extra` field;
  * a value type only one SDK names, with exactly the fields of a value type the other SDKs name, is that type (one
    schema generated under another name); a Python/TypeScript alias over built-in types only is not a feature;
  * a value type's fields (and an enum's values) are the options of the type's feature.
"""

from __future__ import annotations

import argparse
import ast
import collections
import json
import re
import sys
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
LOCKS = ROOT / "sdks/generator/api"
FEATURES = ROOT / "sdks/generator/surface/surface.json"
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


def module_functions() -> set:
    """The PascalCase names of the stateless module functions surface/functions.json lists."""
    doc = json.loads((ROOT / "sdks/generator/surface/functions.json").read_text(encoding="utf-8"))
    rows = doc["functions"] if isinstance(doc, dict) else doc
    return {"".join(w[:1].upper() + w[1:] for w in r["name"].split("_")) for r in rows}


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
    m = re.match(r"^(field|attribute) (\w+)\.(\w+)(?:: (.*?))?(?: = .*)?$", rest)
    if m:
        d.owner, d.name, d.kind, d.ret = m.group(2), m.group(3), "field", m.group(4) or ""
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
    rest = line[len("index: "):]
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
        if name.startswith("["):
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
        if not d.owner and d.name.startswith("New") and len(d.name) > 3:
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
        m = re.match(r"^(.*\S)\s+(\w+)$", p.split("=")[0].strip())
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
    return out


# ----------------------------------------------------------------------------------------------------------------------
# Canonical symbols
# ----------------------------------------------------------------------------------------------------------------------


def key(name: str) -> str:
    return re.sub(r"[^0-9a-z]", "", name.lower())


ASYNC_SUFFIX = re.compile(r"(?i)_?async$")
OBJECT_PROTOCOL = {
    "python": {"__repr__", "__str__", "__eq__", "__ne__", "__hash__", "__slots__", "__post_init__", "__copy__",
               "__deepcopy__", "__reduce__", "__getattr__", "__setattr__", "__delattr__", "__dir__", "__init_subclass__",
               "__class_getitem__", "__bool__", "__match_args__", "__call__", "__iter__", "__next__", "__aiter__", "__anext__"},
    "typescript": {"toJSON", "toString", "[Symbol.iterator]", "[Symbol.asyncIterator]"},
    "go": {"MarshalJSON", "UnmarshalJSON", "String", "GoString", "Format"},
    "csharp": {"ToString", "Equals", "GetHashCode", "Deconstruct", "operator", "PrintMembers", "GetEnumerator", "GetAsyncEnumerator"},
    "java": {"equals", "hashCode", "toString", "iterator", "hasNext", "spliterator"},
}
# Request fields the SDK fills from what the host object implements (host facts Rust decides on), never from the caller: the
# connector's query and scan methods. Python and TypeScript read the facts off the connector without a field for them.
SDK_FILLED_OPTIONS = frozenset({"connectorquery", "connectorscan"})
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


def type_key(sdk: str, name: str, interface: bool = False, error: bool = True) -> str:
    if sdk == "csharp" and interface and re.match(r"^I[A-Z]", name):
        name = name[1:]
    if sdk == "go" and name in ("Client", "Error"):
        name = "Ish" + name
    for suffix in ("Exception", "Error"):
        if error and name.endswith(suffix) and len(name) > len(suffix):
            return "error:" + key(name[: -len(suffix)])
    return key(name)


@dataclass
class Sym:
    feature: str  # "<type>", "<type>.<member>" or ".<module-level name>"
    kind: str  # type | value | member | field
    form: str = "blocking"  # call form: blocking | async
    handlers: frozenset = frozenset()  # handler forms a callback parameter accepts: blocking, async
    options: frozenset = frozenset()
    required: frozenset = frozenset()
    decl: Decl | None = None


class Language:
    """The per-language rules: callback parameters and async results."""

    def __init__(self, sdk: str, decls: list[Decl]):
        self.sdk = sdk
        self.types = {d.name: d for d in decls if d.kind == "type"}
        self.types.update({d.name: d for d in decls if sdk == "python" and d.kind == "const" and re.match(r"^(typing\.)?Callable\b", d.ret)})
        self.methods = collections.defaultdict(list)
        members = collections.defaultdict(list)
        for d in decls:
            if d.kind == "method":
                self.methods[d.owner].append(d)
            if d.owner and d.kind not in ("type", "skip"):
                members[d.path or d.owner].append(d)
        # An interface of methods alone (a host storage connector) is a handler object, not a data record with methods.
        self.only_methods = {name for name, ms in members.items() if all(m.kind == "method" for m in ms)}
        # Callback signatures: the type of one callback (a Go func type or one-method interface, a C# delegate, a Java
        # one-method interface, a TypeScript function type, a Python Callable alias or one-method Protocol). A callback
        # parameter's handler forms are its feature; the name of its signature type is how the language spells it.
        self.signatures = set()
        nested = collections.defaultdict(list)
        for d in decls:
            if d.kind == "type" and d.path:
                nested[d.path].append(d)
        for d in decls:
            if d.kind != "type":
                continue
            path = f"{d.path}.{d.name}" if d.path else d.name
            body = members.get(path if sdk in ("csharp", "java") else d.name, [])
            body = [m for m in body if not m.static]  # static members of a callback type are factories, not part of its signature
            calls = [m for m in body if m.kind == "method"]
            if d.type_kind in ("func", "delegate"):
                self.signatures.add(d.name)
            elif d.type_kind == "interface" and len(calls) == 1 and len(body) == 1 and calls[0].params and not [
                    b for b in d.bases if sdk != "python" or last_name(re.sub(r"[<\[(].*", "", b).strip()) not in ("Protocol", "Generic")]:
                # a one-method interface (a Python one-method Protocol too, whatever its method's name) is a callback
                # signature; a callback takes the request it serves: a no-argument getter is not one
                self.signatures.add(d.name)
            elif d.type_kind == "interface" and sdk == "java" and len(calls) <= 1 and len(body) == len(calls) and nested.get(path) and all(
                    n.type_kind == "interface" for n in nested[path]):
                self.signatures.add(d.name)  # a callback interface whose variants (e.g. its Async form) are nested in it
                self.signatures |= {n.name for n in nested[path]}
        if sdk == "python":
            self.signatures |= {d.name for d in decls if d.kind == "const" and re.match(r"^(typing\.)?Callable\b", d.ret)}
        # The native async and cancellation primitives: the Go Future, the cancellation parameter types.
        self.nested = nested
        self.subtypes = collections.defaultdict(list)
        for d in decls:
            if d.kind == "type":
                for b in d.bases:
                    self.subtypes[last_name(re.sub(r"[<\[(].*", "", b).strip())].append(d)
        # An interface is implemented by the types that declare it: by a base list (C#, Java, Python, TypeScript) or, in Go,
        # structurally, by declaring all of its methods. A parameter typed by an interface accepts every implementer.
        if sdk == "go":
            ifaces = {d.name: {m.name for m in self.methods.get(d.name, [])} for d in decls if d.kind == "type" and d.type_kind == "interface"}
            for d in decls:
                if d.kind == "type" and d.type_kind != "interface":
                    have = {m.name for m in self.methods.get(d.name, [])}
                    for iname, need in ifaces.items():
                        if need and need <= have and iname != d.name:
                            self.subtypes[iname].append(d)
        self.primitives = {"Future"} if sdk == "go" else set()
        self.primitives |= {d.name for d in decls if d.kind == "type" and re.search(r"cancellationtoken$|^cancellation$", key(d.name))}
        # a Python/TypeScript alias over built-in and JSON types only (`type StorageInteger = number`) is a spelling of a
        # language type, not a feature
        if sdk in ("python", "typescript"):
            declared_names = {d.name for d in decls if (d.kind == "type" and d.type_kind != "alias") or d.kind == "const"} | {
                d.owner for d in decls if d.owner}
            for d in decls:
                if d.kind == "type" and d.type_kind == "alias" and d.name not in declared_names and not re.search(r"[\"']", d.ret) and not (
                        set(re.findall(r"[A-Za-z_]\w*", d.ret)) & declared_names):
                    self.primitives.add(d.name)
        for d in decls:
            for p in d.params:
                if cancellation_param(sdk, p):
                    self.primitives |= {last_name(n) for n in re.findall(r"[A-Za-z_][\w.]*", p.type) if last_name(n) in self.types}

    def tk(self, name: str) -> str:
        t = self.types.get(name)
        return type_key(self.sdk, name, bool(t and t.type_kind == "interface"), self.is_error(name))

    def is_error(self, name: str, seen: frozenset = frozenset()) -> bool:
        """An error type: the SDK's base error, a type deriving from the language's exception type, or (Go) a type with
        an Error() method. A value type whose name merely ends in Error is not one."""
        if name in ("Error", "Exception", "RuntimeException", "BaseException", "IshError", "IshException"):
            return True
        t = self.types.get(name)
        if t is None or name in seen:
            return False
        if self.sdk == "go":
            return any(m.name == "Error" for m in self.methods.get(name, []))
        return any(self.is_error(last_name(re.sub(r"[<\[(].*", "", b).strip()), seen | {name}) for b in t.bases)

    def callback(self, typ: str, depth: int = 0) -> frozenset | None:
        """Handler forms a parameter of this type accepts, or None when it is not a callback."""
        s, t = self.sdk, typ.replace(" ", "")
        names = re.findall(r"[A-Za-z_][\w.]*", typ)
        declared = [self.types[last_name(n)] for n in names if last_name(n) in self.types]
        # a declared table/alias over callback signatures (a Go `HostHandlers map[string]HostHandler`) is a callback
        for d in list(declared):
            if d.name not in self.signatures and d.type_kind == "alias" and d.ret and d.ret != typ:
                inner = self.callback(d.ret)
                if inner:
                    # a handler table (a Go `HostHandlers map[string]HostHandler` with Add and AddAsync) also accepts what its
                    # registration methods accept
                    registered = frozenset().union(*(self.callback(p.type, depth + 1) or frozenset()
                                                      for m in self.methods.get(d.name, []) for p in m.params)) if depth < 2 else frozenset()
                    return inner | self.sub_forms(declared) | registered
        sub = self.sub_forms(declared)
        # a handler table class (a C# `HostHandlers : Dictionary<string, HostHandler>` with Add overloads) accepts what
        # its base collection and its methods' callback parameters accept
        for d in declared:
            if d.type_kind == "class" and d.name not in self.signatures and d.bases and depth < 2:
                base = frozenset().union(*(self.callback(b, depth + 1) or frozenset() for b in (d.generic_bases or d.bases)))
                if base:
                    return base | frozenset().union(*(self.callback(p.type, depth + 1) or frozenset()
                                                      for m in self.methods.get(d.name, []) for p in m.params))
        if any(d.name in self.signatures for d in declared) and s != "python" and s != "typescript":
            # an interface that has implementers stands for them: its own method's result is not a handler form
            standing = [d for d in declared if d.type_kind == "interface" and self.subtypes.get(d.name)
                        and all(x.type_kind in ("func", "delegate") for x in self.subtypes[d.name])]
            if standing and len(standing) == len([d for d in declared if d.name in self.signatures]):
                return sub
            text = t + "".join(d.name + d.ret + "".join(m.ret for m in self.methods.get(d.name, [])) for d in declared)
            return (frozenset({"async"}) if re.search(r"Async|Future\[|ValueTask|Task<|CompletableFuture|CompletionStage", text) else frozenset({"blocking"})) | sub
        if s == "python":
            if "Callable" in t or any(d.type_kind == "interface" or d.name in self.signatures for d in declared):
                return frozenset({"blocking", "async"})
            return None
        if s == "typescript":
            # an interface with methods is a handler object (a host storage connector); each declared one is one form
            objects = [d for d in declared if d.type_kind == "interface" and self.methods.get(d.name) and d.name in self.only_methods]
            func = "=>" in t or any(d.type_kind == "func" for d in declared) or any(
                d.type_kind == "interface" and not any(True for _ in self.methods.get(d.name, [])) and "(" in d.ret for d in declared) or objects
            if not func:
                return None
            if objects:
                return frozenset().union(*(frozenset({"async"}) if re.search(
                    r"Promise<|AsyncIterable|AsyncGenerator", "".join(m.ret for m in self.methods[d.name])) else frozenset({"blocking"})
                    for d in objects))
            text = typ + "".join(d.ret for d in declared)
            return frozenset({"blocking", "async"}) if re.search(r"Promise<|AsyncIterable|AsyncGenerator", text) else frozenset({"blocking"})
        if s == "go":
            func = t.startswith("func(") or any(d.type_kind in ("func", "interface") and d.name not in ("Client",) for d in declared)
            if not func:
                return None
            text = t + "".join(d.name + d.ret for d in declared)
            return frozenset({"async"}) if re.search(r"Async|\*?Future\[", text) else frozenset({"blocking"})
        if s == "csharp":
            func = re.match(r"^(Func|Action)<", t) or any(d.type_kind in ("delegate", "interface") for d in declared)
            if not func:
                return None
            text = t + "".join(d.name + d.ret for d in declared)
            return frozenset({"async"}) if re.search(r"ValueTask|Task<|Task>|Task\)|\bTask$|Async", text) else frozenset({"blocking"})
        # java
        func = (re.match(r"^(java\.util\.function\.)?(\w*(Function|Consumer|Supplier|Predicate|Operator)|Runnable|Callable)\b", t)
                and not any(d.type_kind in ("record", "class") for d in declared)) or any(
            d.type_kind == "interface" for d in declared)
        if not func:
            return None
        return (frozenset({"async"}) if re.search(r"CompletableFuture|CompletionStage|\.Async\b|(^|\.)Async\w*$", t) else frozenset({"blocking"})) | sub

    def sub_forms(self, declared: list) -> frozenset:
        """A callback type covers the handler forms of its declared subtypes too (a Java `HostHandler` whose nested
        `HostHandler.Async` extends it): the type set a parameter accepts is what counts."""
        out = set()
        for d in declared:
            path = f"{d.path}.{d.name}" if d.path else d.name
            for sub in self.subtypes.get(d.name, []) + self.nested.get(path, []):
                if sub.name != d.name:
                    # a func/delegate type's own signature decides; the methods of a type without one (an interface or class) do
                    methods = "" if sub.type_kind in ("func", "delegate") else "".join(m.ret for m in self.methods.get(sub.name, []))
                    out |= {"async"} if re.search(r"Async|CompletableFuture|CompletionStage|ValueTask|Task<|Future\[", sub.name + sub.ret + methods) else {"blocking"}
        return frozenset(out)

    def async_result(self, ret: str) -> bool:
        r = ret.replace(" ", "")
        return {
            "python": lambda: bool(re.match(r"^(Awaitable|Coroutine|AsyncIterator|AsyncIterable|AsyncGenerator)\b", r)),
            "typescript": lambda: r.startswith(("Promise<", "AsyncIterable", "AsyncIterableIterator", "AsyncGenerator")),
            "go": lambda: bool(re.match(r"^\(?\*?Future\[", r)),
            "csharp": lambda: bool(re.match(r"^(Task|ValueTask|IAsyncEnumerable)\b", r)),
            "java": lambda: bool(re.search(r"(CompletableFuture|CompletionStage)<", r)) or bool(re.match(r"^(\w+\.)*Async\w+$", r)),
        }[self.sdk]()


def member_symbol(lang: Language, d: Decl, owner: str) -> Sym:
    sdk = lang.sdk
    name, form = d.name, ("async" if d.is_async else "blocking")
    if name in RELEASE.get(sdk, {}):
        return Sym(f"{owner}.close", "member", RELEASE[sdk][name], decl=Decl(**{**d.__dict__, "params": []}))
    if d.kind == "ctor":
        name = "new"
    elif ASYNC_SUFFIX.search(name) and key(name) != "async":
        name = ASYNC_SUFFIX.sub("", name)
        form = "async"
    handlers: set = set()
    for p in d.params:
        h = lang.callback(p.type)
        if h:
            handlers |= h
    # `<member>Async` with an async handler and a blocking result is the async-handler form of the blocking call (Go, Java)
    if form == "async" and not d.is_async and "async" in handlers and not lang.async_result(d.ret) and sdk in ("go", "java"):
        form = "blocking"
    return Sym(f"{owner}.{key(name)}", "member", form, frozenset(handlers), decl=d)


def open_enums(items: list[Decl]) -> list[Decl]:
    """A generated Java value class with a static `fromValue` returning itself is an enum that carries any string to Rust
    (which validates it): its `public static final` constants are the enum's members."""
    names = {d.owner for d in items if d.kind == "method" and d.name == "fromValue" and d.static and d.ret == d.owner}
    return [Decl(**{**d.__dict__, "type_kind": "enum"}) if d.kind == "type" and d.name in names else
            Decl(**{**d.__dict__, "kind": "enum-member"}) if d.kind == "field" and d.owner in names and d.static else d for d in items]


def symbols(decls: dict[str, list[Decl]]) -> tuple[dict[str, list[Sym]], dict[str, list[Decl]]]:
    syms: dict[str, list[Sym]] = {}
    unparsed: dict[str, list[Decl]] = {}
    for sdk, items in decls.items():
        items = open_enums(items) if sdk == "java" else items
        lang = Language(sdk, items)
        tk = lang.tk
        records = {d.name for d in items if d.kind == "type" and d.type_kind == "record"}
        enums = {d.name for d in items if d.kind == "type" and d.type_kind == "enum"}
        # A C#/Java class with only static members (no constructor) is a namespace: its members are module-level.
        holders = set()
        if sdk in ("csharp", "java"):
            owned = collections.defaultdict(list)
            for d in items:
                if d.owner and d.kind != "type":
                    owned[d.path].append(d)
            for d in items:
                if d.kind == "type" and d.type_kind == "class":
                    path = f"{d.path}.{d.name}" if d.path else d.name
                    body = owned.get(path, [])
                    if body and all(x.static for x in body):
                        holders.add(path)
        go_types = sorted((d.name for d in items if d.kind == "type" and sdk == "go"), key=len, reverse=True)
        out, bad = [], []
        for d in items:
            if d.kind == "skip":
                continue
            if d.kind == "?":
                bad.append(d)
                continue
            if sdk == "java" and d.path.endswith(".Builder") and d.path.split(".")[-2] in records:
                rec = d.path.split(".")[-2]  # a Java value record's builder: its construction form
                out.append(Sym(tk(rec), "type", decl=d) if d.kind == "ctor" or d.name == "build" else
                           Sym(f"{tk(rec)}.{key(d.name)}", "field", decl=d))
                continue
            if sdk == "java" and d.owner in records and (d.name in ("builder", "toBuilder") or (d.kind == "type" and d.name == "Builder")):
                out.append(Sym(tk(d.owner), "type", decl=d))
                continue
            if d.kind == "type" and (f"{d.path}.{d.name}" if d.path else d.name) in holders:
                continue
            if (d.kind == "type" or (sdk == "python" and d.kind == "const")) and (d.name in lang.signatures or d.name in lang.primitives):
                continue
            if d.owner and (d.owner in lang.signatures or d.owner in lang.primitives or any(
                    part in lang.signatures or part in lang.primitives for part in d.path.split("."))):
                continue
            if "cancellationtoken" in key(d.name) and d.kind in ("method", "function"):
                continue  # creating, cancelling or freeing the native cancellation primitive belongs to the primitive
            if sdk == "go" and d.kind == "function" and not d.owner and re.match(r"^\*Future\[\w+\]$", d.ret) and re.search(r"\w\[\w+ any\]\(", d.raw):
                continue  # the generic spawner of Go's native future type is the language's async primitive, not a feature
            if d.kind == "type":
                out.append(Sym(tk(d.name), "type", decl=d))
                continue
            if d.path in holders:
                d = Decl(**{**d.__dict__, "owner": ""})
            if sdk == "go" and d.kind == "method" and re.match(r"^iter\.Seq", d.ret):
                out.append(Sym(tk(d.owner), "type", decl=d))  # Go's range-over-func iteration: the type's iteration protocol
                continue
            if d.owner and ((d.name in OBJECT_PROTOCOL[sdk] and not (d.kind == "field" and not d.name.startswith("__"))) or (d.owner in enums and d.name in ENUM_PROTOCOL.get(sdk, ()))
                            or (sdk == "go" and d.name in GO_ERROR_PROTOCOL and tk(d.owner).startswith("error:"))):
                out.append(Sym(tk(d.owner), "type", decl=d))
                continue
            if sdk == "go" and d.kind == "const" and re.match(r"^Err[A-Z]", d.name) and f"{d.name[3:]}Error" in lang.types:
                out.append(Sym(tk(f"{d.name[3:]}Error"), "type", decl=d))  # a Go sentinel is its error's identity
                continue
            if sdk == "go" and d.kind == "const":
                m = re.match(r"^(\w+)\s*=", d.ret)
                if m and m.group(1) in lang.types and d.name.startswith(m.group(1)) and d.name != m.group(1):
                    out.append(Sym(f"{tk(m.group(1))}.{key(d.name[len(m.group(1)):])}", "field", decl=d))
                    continue
            if d.kind == "embedded":
                continue
            if sdk == "go" and d.kind == "function":
                # Go has no static members: the package function <Type><Member> is the static member of <Type>.
                t = next((t for t in go_types if d.name.startswith(t) and len(d.name) > len(t) and d.name[len(t)].isupper()), None)
                if t and d.name not in module_functions():
                    # (a stateless module function of functions.json that merely starts with a type's name stays a module function)
                    d = Decl(**{**d.__dict__, "owner": t, "kind": "method", "name": d.name[len(t):], "static": True})
            owner = tk(d.owner) if d.owner else ""
            if (d.kind == "method" and not d.static and len([p for p in d.params if not cancellation_param(sdk, p)]) == 1
                    and last_name(re.sub(r"<.*", "", d.ret).strip()) == d.owner and not key(d.name).startswith("add")
                    and (not ASYNC_SUFFIX.search(d.name) or lang.callback(d.params[0].type))):
                # a fluent setter (one argument, returns its own object): an option of a value type, the same feature as a
                # field of that name in another SDK, otherwise a member taking that option
                sym = member_symbol(lang, d, owner)
                sym.kind = "setter"
                out.append(sym)
                continue
            if d.kind == "method" and key(d.name) == "extra" and not d.params and not d.static:
                d = Decl(**{**d.__dict__, "kind": "field"})  # the open-schema slot read through an accessor
            if d.kind in ("field", "enum-member", "const"):
                # A callback-typed field holds a host handler: `<x>Async` holding an async handler is the async-handler
                # form of field <x> (a Python/TypeScript callable field accepts both), as for members.
                handlers = lang.callback(d.ret) if d.kind == "field" and d.ret else None
                name = d.name
                if handlers and ASYNC_SUFFIX.search(name) and key(name) != "async":
                    name = ASYNC_SUFFIX.sub("", name)
                out.append(Sym(f"{owner}.{key(name)}", "field", handlers=frozenset(handlers or ()), decl=d))
                continue
            out.append(member_symbol(lang, d, owner))
        # Inherited members: a member of a public base type or a Go embedded type is a member of the type.
        bases: dict[str, set[str]] = collections.defaultdict(set)
        only: dict[tuple[str, str], tuple[str, set]] = {}  # (type, base) -> ("omit" | "pick", member keys)
        for d in items:
            for b in d.bases:
                m = re.match(r"^(Omit|Pick|Partial|Required|Readonly)<(.*)>$", b.strip(), re.S) if sdk == "typescript" else None
                if m:
                    # a TypeScript utility type over other types (or a mapped type over them) inherits their members
                    args = split_top(m.group(2))
                    refs = {last_name(x) for x in re.findall(r"[A-Za-z_][\w.]*", args[0]) if last_name(x) in lang.types}
                    keys = {key(k) for k in re.findall(r'"(\w+)"', args[1])} if len(args) > 1 else set()
                    for r in refs:
                        bases[tk(d.name)].add(tk(r))
                        if m.group(1) in ("Omit", "Pick"):
                            only[(tk(d.name), tk(r))] = (m.group(1).lower(), keys)
                    continue
                b = last_name(re.sub(r"[<\[].*", "", b).strip())
                if b in lang.types:
                    bases[tk(d.name)].add(tk(b))
            if d.kind == "embedded" and d.name in lang.types:
                bases[tk(d.owner)].add(tk(d.name))
        members: dict[str, list[Sym]] = collections.defaultdict(list)
        for s_ in out:
            if "." in s_.feature:
                members[s_.feature.split(".", 1)[0]].append(s_)

        def inherited(t: str, seen: set) -> list[Sym]:
            found = []
            for b in sorted(bases.get(t, ())):
                if b not in seen:
                    seen.add(b)
                    got = members.get(b, []) + inherited(b, seen)
                    if (t, b) in only:
                        how, keys = only[(t, b)]
                        got = [x for x in got if (x.feature.split(".", 1)[1] in keys) == (how == "pick")]
                    found += got
            return found

        for t in list(bases):
            own = {s_.feature for s_ in members.get(t, [])}
            for s_ in inherited(t, {t}):
                member = s_.feature.split(".", 1)[1]
                if member != "new" and f"{t}.{member}" not in own:
                    out.append(Sym(f"{t}.{member}", s_.kind, s_.form, s_.handlers, decl=s_.decl))
        syms[sdk] = out
        unparsed[sdk] = bad
    # The Go collision rule (sdks/generator/surface_spec.py go_constructor_function): a Go package function cannot share
    # a package type's name, so module function <t> next to type <T> is spelled New<T>, Go's constructor idiom. A Go
    # New<T> is therefore also module function `.<t>` wherever another SDK declares that module function.
    module = {s_.feature for sdk, out in syms.items() if sdk != "go" for s_ in out if s_.feature.startswith(".")}
    for s_ in list(syms.get("go", [])):
        if s_.decl is not None and s_.decl.kind == "ctor" and s_.feature.endswith(".new") and "." + s_.feature[:-4] in module:
            syms["go"].append(Sym("." + s_.feature[:-4], s_.kind, s_.form, s_.handlers, decl=s_.decl))
    return syms, unparsed


UNTYPED = re.compile(r"^(Mapping|MutableMapping|dict|Dict|JsonObject|JsonValue|Record<string,\w+>|map\[string\](any|interface\{\})|"
                     r"(java\.util\.)?Map<String,\??(Object|JsonNode|\?)>|JsonNode|ObjectNode|JsonElement|IDictionary<string,object\??>|"
                     r"IReadOnlyDictionary<string,object\??>|Dictionary<string,object\??>|Any|any|object|Object|unknown)(\[.*\])?\??$")


REQUEST_PARAMS = {"request", "req", "r", "options", "opts", "input", "fields", "defaults"}


def inline_members(text: str) -> list:
    """The members (name, type) of a TypeScript inline object type `{ a: T; b?: U; [extra: string]: V }`: the top-level
    members only, so a function-typed member's own parameters are not members of the object."""
    body = text.strip()
    body = body[1:body.rindex("}")] if body.startswith("{") and "}" in body else body
    out = []
    for part in split_top(body.replace(";", ","), ","):
        m = re.match(r"^\s*(?:readonly\s+)?(?:\[(\w+)\s*:[^\]]*\]|(\w+))\??\s*:\s*(.*)$", part, re.S)
        if m:
            out.append((m.group(1) or m.group(2), m.group(3).strip()))
    return out


def option_sets(syms: dict[str, list[Sym]], langs: dict[str, Language]) -> dict[str, list[Sym]]:
    """Options of every member: parameters by canonical name, after flattening. A parameter whose type is a value type
    (fields or fluent setters only) stands for that type's fields, and a field named `request` of a value type for the
    request's fields, so options in a request object and options as separate arguments are one option set. An untyped
    map parameter (Mapping, JsonObject, map[string]any, JsonNode, ...) carries every option (`*`)."""
    out = {}
    for sdk, items in syms.items():
        lang = langs[sdk]
        fields: dict[str, dict] = collections.defaultdict(dict)
        field_handlers: dict[str, dict] = collections.defaultdict(dict)
        members: dict[str, set] = collections.defaultdict(set)
        callable_types = set()
        for s_ in items:
            if "." in s_.feature and not s_.feature.startswith("."):
                t, m = s_.feature.split(".", 1)
                members[t].add(m)
                if s_.kind in ("field", "setter"):
                    fields[t][m] = s_
                    field_handlers[t][m] = field_handlers[t].get(m, frozenset()) | s_.handlers  # `<x>` and `<x>Async`
                elif s_.kind == "member" and m != "new":
                    callable_types.add(t)
        value_types = {t for t in fields if t not in callable_types}
        # a request/options object (a data type a call takes: its name says so) stands for its fields even when it also
        # has builder conveniences (add_tool, ...)
        request_types = value_types | {t for t in fields if t.endswith(("request", "options", "input", "fields"))}

        def expand(typ: str, depth: int = 0) -> list[str]:
            """The union members of a parameter type, through Optional[...] and declared type aliases."""
            typ = re.sub(r"^(Optional|Union)\[(.*)\]$", r"\2", typ.strip())
            parts = []
            for x in split_top(typ, "|"):
                x = x.strip()
                alias = lang.types.get(last_name(x))
                if alias is not None and alias.type_kind == "alias" and alias.ret and depth < 4 and sdk != "go" and not UNTYPED.match(x.replace(" ", "")):
                    parts += expand(alias.ret.lstrip("= ").strip(), depth + 1)
                else:
                    parts.append(x)
            return parts

        def refs(typ: str) -> list[str]:
            return [lang.tk(last_name(n)) for n in re.findall(r"[A-Za-z_][\w.]*", typ)]

        def flatten(t: str, seen: frozenset) -> set:
            names = set()
            for m, f in fields[t].items():
                ftype = f.decl.ret if f.kind == "field" else (f.decl.params[0].type if f.decl.params else "")
                if cancellation_param(sdk, Param(m, ftype or "")):
                    continue
                inner = [r for r in refs(ftype or "") if r in request_types and r not in seen]
                if m == "request" and inner:
                    names |= flatten(inner[0], seen | {inner[0]})
                else:
                    names.add(m)
            return names

        def flat_handlers(t: str, seen: frozenset) -> frozenset:
            """The handler forms the callback members of a request type accept (through nested `request` members)."""
            out = frozenset()
            for m, f in fields[t].items():
                ftype = f.decl.ret if f.kind == "field" else (f.decl.params[0].type if f.decl.params else "")
                inner = [r for r in refs(ftype or "") if r in request_types and r not in seen]
                out |= flat_handlers(inner[0], seen | {inner[0]}) if m == "request" and inner else field_handlers[t][m]
            return out

        res = []
        for s_ in items:
            d = s_.decl
            if s_.kind not in ("member", "setter") or d.kind not in ("method", "ctor", "function"):
                res.append(s_)
                continue
            owner = s_.feature.split(".", 1)[0]
            opts, required, handlers = set(), set(), set(s_.handlers)
            for p in d.params:
                if cancellation_param(sdk, p):
                    continue
                if sdk == "typescript" and p.type.strip().startswith("{"):
                    inline = inline_members(p.type)
                    names = {key(n) for n, t in inline if not cancellation_param(sdk, Param(n, t))}
                    p = Param(p.name, p.type, True)
                else:
                    parts = expand(p.type)
                    cands = [c for x in parts for c in refs(x)]
                    # the call's request/options object: by parameter name or by its type's name (a `tool: ToolDefinition`
                    # argument is one option, `tool`)
                    is_request = key(p.name) in REQUEST_PARAMS or any(c.endswith(("request", "options", "input", "fields")) for c in cands)
                    hit = next((c for c in cands if c in request_types), None) if is_request else None
                    if "ishclient" in cands:
                        names = {"client"}
                    elif hit:
                        names = flatten(hit, frozenset({hit})) - SDK_FILLED_OPTIONS
                        handlers |= flat_handlers(hit, frozenset({hit}))
                        if d.kind != "ctor":
                            names -= {"handle"} if "handle" in members.get(owner, ()) else set()
                        if any(UNTYPED.match(x.replace(" ", "")) for x in parts):
                            names.add("*")
                        p = Param(p.name, p.type, True)
                    elif any(UNTYPED.match(x.replace(" ", "")) for x in parts) and key(p.name) in ("request", "req", "options", "opts", "fields", "input"):
                        names = {"*"}
                    else:
                        # a callback parameter `<x>Async` is the async-handler form of option <x>, as for callback fields
                        pname = ASYNC_SUFFIX.sub("", p.name) if key(p.name) != "async" and ASYNC_SUFFIX.search(p.name) and lang.callback(p.type) else p.name
                        names = {key(pname) or key(p.type)}
                opts |= names
                if not p.optional:
                    required |= names
            res.append(Sym(s_.feature, s_.kind, s_.form, frozenset(handlers), frozenset(opts), frozenset(required), d))
        out[sdk] = res
    return out


# ----------------------------------------------------------------------------------------------------------------------
# Features
# ----------------------------------------------------------------------------------------------------------------------


def equivalents(syms: dict[str, list[Sym]]) -> dict[str, list[Sym]]:
    """A value type only one SDK names, with exactly the fields of a value type the other SDKs name (one schema,
    generated under another name), is that type: its features are renamed to it."""
    types = {sdk: {s_.feature for s_ in items if s_.kind == "type"} for sdk, items in syms.items()}
    shape = {sdk: collections.defaultdict(set) for sdk in syms}
    for sdk, items in syms.items():
        for s_ in items:
            if s_.kind in ("field", "setter") and "." in s_.feature and not s_.feature.startswith("."):
                t, m = s_.feature.split(".", 1)
                shape[sdk][t].add(m)
    out = {}
    for sdk, items in syms.items():
        others = [o for o in syms if o != sdk]
        own = {t for t in types[sdk] if not any(t in types[o] for o in others)}
        missing = {t for o in others for t in types[o]} - types[sdk]
        by_shape = collections.defaultdict(set)
        for t in missing:
            for o in others:
                if t in types[o] and len(shape[o][t]) >= 2:
                    by_shape[frozenset(shape[o][t])].add(t)
        rename = {}
        for u in own:
            cands = by_shape.get(frozenset(shape[sdk][u]), set()) if len(shape[sdk][u]) >= 2 else set()
            if len(cands) == 1:
                rename[u] = next(iter(cands))
        if len(set(rename.values())) != len(rename):
            dup = collections.Counter(rename.values())
            rename = {u: t for u, t in rename.items() if dup[t] == 1}
        res = []
        for s_ in items:
            head, dot, rest = s_.feature.partition(".")
            if head in rename:
                s_ = Sym(rename[head] + dot + rest, s_.kind, s_.form, s_.handlers, s_.options, s_.required, s_.decl)
            res.append(s_)
        out[sdk] = res
    return out


def features_of(syms: dict[str, list[Sym]]) -> tuple[dict, dict]:
    """(features, per-SDK view). A value type's fields are its options; every other member is a feature. A fluent
    setter is a field where another SDK has that field (or its object is a value type), otherwise a member."""
    per: dict[str, dict[str, dict]] = collections.defaultdict(dict)
    callable_owner = collections.defaultdict(set)
    field_features = set()
    for sdk, items in syms.items():
        for s_ in items:
            if s_.kind == "member" and "." in s_.feature and not s_.feature.endswith(".new"):
                callable_owner[s_.feature.split(".", 1)[0]].add(sdk)
            if s_.kind == "field":
                field_features.add(s_.feature)
    for sdk, items in syms.items():
        for s_ in items:
            owner = s_.feature.split(".", 1)[0] if "." in s_.feature else s_.feature
            kind = s_.kind
            if kind == "setter":
                kind = "field" if (s_.feature in field_features or not callable_owner.get(owner)) else "member"
            if kind == "field" and owner and not callable_owner.get(owner):
                entry = per[owner].setdefault(sdk, {"kind": "type", "forms": {}})
                name = s_.feature.split(".", 1)[1]
                entry["forms"].setdefault("blocking", [set(), set()])[0].update(
                    [f"{name}:{h}-handler" for h in sorted(s_.handlers)] if s_.handlers else [name])
                continue
            kind = "type" if kind == "type" else ("field" if kind == "field" else "member")
            entry = per[s_.feature].setdefault(sdk, {"kind": kind, "forms": {}})
            forms = [s_.form] if kind == "member" else ["blocking"]
            if kind in ("member", "field") and s_.handlers:
                forms = [f"{s_.form}/{h}-handler" for h in sorted(s_.handlers)]
            for f in forms:
                slot = entry["forms"].setdefault(f, [set(), None])
                if kind == "member":
                    slot[0] |= s_.options
                slot[1] = set(s_.required) if slot[1] is None else slot[1] & s_.required
    features = {}
    for feat, by_sdk in sorted(per.items()):
        kinds = {v["kind"] for v in by_sdk.values()}
        forms = sorted(set().union(*(v["forms"] for v in by_sdk.values())))
        # a call form without a recognised handler is not a form of its own where other SDKs take handlers in it: that
        # SDK lacks the handler forms instead
        forms = [f for f in forms if "/" in f or not any(g.startswith(f + "/") for g in forms)]
        entry = {"id": feat, "object": feat.split(".", 1)[0] if "." in feat else feat,
                 "kind": "type" if "type" in kinds else sorted(kinds)[0], "forms": {}}
        for f in forms:
            opts = set().union(*(v["forms"][f][0] for v in by_sdk.values() if f in v["forms"])) - {"*"}
            entry["forms"][f] = {"options": sorted(opts)}
        features[feat] = entry
    return features, per


UNTYPED_COVER: collections.Counter = collections.Counter()


def gaps_of(features: dict, per: dict) -> list[str]:
    gaps = []
    for feat, entry in features.items():
        for sdk in SDKS:
            have = per.get(feat, {}).get(sdk)
            if have is None:
                gaps.append(f"{feat} / {sdk} / missing")
                continue
            for form, spec in entry["forms"].items():
                if form not in have["forms"]:
                    gaps.append(f"{feat} / {sdk} / {form} form")
                    continue
                opts, req = have["forms"][form]
                for o in spec["options"]:
                    if o not in opts:
                        if "*" in opts:
                            UNTYPED_COVER[sdk] += 1  # carried by an untyped map: a typing difference, not a missing capability
                            continue
                        gaps.append(f"{feat} / {sdk} / {form} option {o}")
    return gaps


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--locks", type=Path, default=LOCKS)
    ap.add_argument("--features", type=Path, default=FEATURES)
    ap.add_argument("--update", action="store_true", help="write the union of the locks to --features (scratch, never surface.json)")
    ap.add_argument("--only", metavar="REGEX", help="report only the gaps of features matching REGEX (no pass/fail on others)")
    args = ap.parse_args(argv)
    decls = load_decls(args.locks)
    langs = {sdk: Language(sdk, decls[sdk]) for sdk in SDKS}
    syms, unparsed = symbols(decls)
    syms = equivalents(option_sets(syms, langs))
    union, per = features_of(syms)
    failures = [f"unparsed / {sdk} / {d.raw}" for sdk in SDKS for d in unparsed[sdk]]
    if args.update:
        if args.features.resolve() == FEATURES.resolve():
            raise SystemExit("surface.json is the curated authority; --update only writes a scratch union (--features PATH)")
        doc = {"schema_version": 1, "source": "sdks/conformance/check_sdk_feature_parity.py --update",
               "feature_count": len(union), "features": list(union.values())}
        args.features.write_text(json.dumps(doc, indent=1) + "\n", encoding="utf-8")
    recorded = json.loads(args.features.read_text(encoding="utf-8")) if args.features.is_file() else {"features": []}
    # the authority: every feature of surface.json, in every SDK, with its forms and options
    features = {f.get("parity_id", f["id"]): {"forms": {k: {"options": v["options"]} for k, v in f["forms"].items()}}
                for f in recorded["features"]}
    for sdk in SDKS:
        for feat in sorted({f for f, v in per.items() if sdk in v} - set(features)):
            failures.append(f"{feat} / {sdk} / unmapped (not in surface.json)")
        for feat, entry in sorted(per.items()):
            have = entry.get(sdk)
            if have is None or feat not in features:
                continue
            for form, (opts, _req) in sorted(have["forms"].items()):
                extra = sorted(o for o in opts - {"*"} if o not in features[feat]["forms"].get(form, {}).get("options", []))
                if form not in features[feat]["forms"]:
                    if any(g.startswith(form + "/") for g in features[feat]["forms"]):
                        continue  # handler-less call form: gaps_of reports the missing handler forms
                    failures.append(f"{feat} / {sdk} / {form} form not in surface.json")
                elif extra:
                    failures.append(f"{feat} / {sdk} / {form} options not in surface.json: {', '.join(extra)}")
    failures += gaps_of(features, per)
    if args.only:
        failures = [line for line in failures if re.search(args.only, line.split(" / ", 1)[0])]
    for line in failures:
        print(line)
    if UNTYPED_COVER:
        print("options carried only by an untyped map (not gaps): " + ", ".join(f"{k} {v}" for k, v in sorted(UNTYPED_COVER.items())), file=sys.stderr)
    print(f"sdk feature parity: {len(features)} features, {len(failures)} gaps", file=sys.stderr)
    return 1 if failures else 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
