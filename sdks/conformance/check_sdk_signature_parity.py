#!/usr/bin/env python3
"""Signature-level parity of the six SDKs (Python, TypeScript, Go, C#, Java and Rust, the crate `ish-harness`).

The goal is that all five SDKs have EXACTLY the same public surface, behaviour and functionality: only casing, the
language's async primitive and its cancellation primitive may differ (ALLOWED in sdk_signature_model.py). This gate
compares, from the public API locks (sdks/generator/api/<sdk>.txt, one line per public declaration of each SDK; Rust's read
from the generated sources of the crate `ish-harness`), every
public type, member, parameter (name, type category, required/optional), result type, blocking and async form, enum shape,
stream API, handler type and error class. There is no allowlist and no per-SDK exception: a difference is a finding.

Findings are grouped by rule (the decided API shape, numbered as in the 0.1.6 plan):
  type            a public type that is not in all five SDKs
  member          a member that is not in all five SDKs (blocking and async forms are separate members)
  signature       a member whose parameters or result differ between SDKs (name, type category, optional, arity, result)
  overload        a member declared more than once (overloads, aliases and shims are not allowed)
  async-form      a call without its blocking or its async form, or a name/result that disagrees about being async
  request-shape   (1) a call that does not take ONE typed request object and return ONE typed response
  implicit-client (3) a process-global/implicit client, an optional `client`, a module function that wraps an operation
  enum-shape      (4) an enum that is not an open string-backed value type, or whose values differ
  stream-api      (5) a stream without sync iteration, async iteration, result() and close(), or with an extra member
  handler         (6) a handler type whose parameters or result differ, or that has no counterpart
  error-class     (7) an error class that is missing, extra, has a language builtin base, or a different member set

Usage: check_sdk_signature_parity.py [--examples N] [--json FILE] [--locks DIR]
Exit status 1 when any finding exists.
"""

from __future__ import annotations

import argparse
import collections
import json
import re
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import sdk_signature_model as sm  # noqa: E402
from sdk_signature_model import SDKS, key  # noqa: E402

ROOT = sm.ROOT
ERROR_CODES = ROOT / "crates/ish-core/schemas/error-codes.json"
HOLDERS = {"csharp": "functions", "java": "functions"}  # C# and Java have no free functions: the static class `Functions`
RAW_JSON = {"json", "map<string,json>", "list<json>", "inline-object", "void-json"}
GLOBAL_CLIENT = re.compile(r"(?i)(default|global|current|shared|ambient)_?client|set_?default|configure(client)?$|^init$")
STREAM_REQUIRED = ("iter", "aiter", "result", "close")
ERROR_BASE_MEMBERS = {"message", "cause"}
# The language's own iteration / disposal protocol members: each is one member of the protocol (`__enter__` and `__aenter__` are two
# protocols), never a blocking/async pair of one call.
PROTOCOL_KEYS = {"iter", "aiter", "enter", "aenter", "exit", "aexit"}
OPEN_STRING_SHAPE = "open-string"
# The members runtime.json itself prescribes (the client's open/close/is_closed/abi_version, the stream's next/request/result/close)
# have their own decided shape, so the request/response rule does not apply to them and the stream may carry next and request.
RUNTIME = json.loads((ROOT / "sdks/generator/describe/runtime.json").read_text(encoding="utf-8"))
CLIENT = key(RUNTIME["client"]["type"])  # the client class, named once in runtime.json, is the same in every SDK
STREAM_MEMBERS = {m["name"] for m in RUNTIME["streams"]["methods"]}
# The operations whose Rust response is not an object (the description gives them no response type): the SDK returns the raw JSON value
# in every language (a wrapper type would be an SDK-only type). Client methods and the facade methods that run such an operation.
DESCRIPTION = json.loads((ROOT / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))
RAW_RESPONSE = {(CLIENT, key(m["name"])) for m in DESCRIPTION["client_methods"] if m["response"] is None} | {
    (key(cls), key(m["name"])) for cls, f in DESCRIPTION["facades"].items()
    for m in (*f["methods"], *f["callback_methods"], *f["dynamic_handler_methods"]) if m["response"] is None}
CLIENT_MEMBERS = {key(m) for m in RUNTIME["client"]["methods"]}
OPTIONAL_EVERYWHERE_TYPES = (
    {key(name) for name, t in DESCRIPTION["types"].items() if t.get("kind") == "struct"}
    | {key(name + "Options") for name in DESCRIPTION["facades"]}
    | {key(cls + "Details") for cls, spec in DESCRIPTION["errors"]["classes"].items() if spec.get("details")}
    | {key(RUNTIME["client"]["options_type"]), key(RUNTIME["agent_handlers"]["type"])}
)


class Findings:
    def __init__(self) -> None:
        self.rows: list[dict] = []

    def add(self, rule: str, feature: str, detail: str, sdks=()) -> None:
        self.rows.append({"rule": rule, "feature": feature, "sdks": sorted(sdks), "detail": detail})


def eq_cat(a: str, b: str) -> bool:
    if a == b:
        return True
    host_error = {"error", "error:base", "error:ish", "exception", "throwable", "cause"}  # Rust: the crate's `Cause`, the boxed std error
    if a in host_error and b in host_error:  # the host language's own error base type as a `cause`: TS `Error`, Python `BaseException`, C# `Exception`, Java `Throwable`
        return True
    number = {"number", "int", "float"}
    if a in number and b in number and "number" in (a, b):
        return True
    ma, mb = re.match(r"^(list|map)<(.*)>$", a), re.match(r"^(list|map)<(.*)>$", b)
    # the same rule inside a collection: TypeScript's one `number` stands for the int or float elements of the others
    return bool(ma and mb and ma.group(1) == mb.group(1) and eq_cat(ma.group(2), mb.group(2)))


def eq_sig(a: sm.Sig, b: sm.Sig) -> str | None:
    """None when two canonical signatures agree, otherwise the first difference."""
    if len(a.params) != len(b.params):
        return f"arity {len(a.params)} vs {len(b.params)}"
    for i, (pa, pb) in enumerate(zip(a.params, b.params)):
        if pa[0] != pb[0]:
            return f"parameter {i + 1} name {pa[0]!r} vs {pb[0]!r}"
        if not eq_cat(pa[1], pb[1]):
            return f"parameter {pa[0]!r} type {pa[1]} vs {pb[1]}"
        if pa[2] != pb[2]:
            return f"parameter {pa[0]!r} {'optional' if pa[2] else 'required'} vs {'optional' if pb[2] else 'required'}"
    if not eq_cat(a.ret, b.ret):
        return f"result {a.ret} vs {b.ret}"
    return None


def groups_of(items: dict, same) -> list[list[str]]:
    """Partition {sdk: value} into groups of SDKs whose values are pairwise `same` (None means equal)."""
    groups: list[list[str]] = []
    for sdk, value in items.items():
        for g in groups:
            if same(items[g[0]], value) is None:
                g.append(sdk)
                break
        else:
            groups.append([sdk])
    return groups


# Types that are a language's own async / cancellation primitive or value wrapper, not part of the described API: the async
# primitive (Rust `BoxFuture`, the nested `Async`/`Blocking` handler interfaces of Java), the cancellation primitive
# (Python/Java `Cancellation`, Rust `CancellationToken`) and Rust's `Float`/`Json` wrappers of the number and JSON
# value types. Only casing, the async primitive and the cancellation primitive may differ, so these are not compared.
NATIVE_TYPES = {"async", "blocking", "boxfuture", "cancellation", "cancellationtoken", "float", "json"}


def holder_move(models: dict) -> None:
    """Move the members of the static `Functions` class of C# and Java to the module level the others have."""
    for sdk, name in HOLDERS.items():
        t = models[sdk].types.pop(name, None)
        if t:
            models[sdk].module.members.update(t.members)


def check_types(models: dict, f: Findings) -> None:
    keys = set().union(*(m.types for m in models.values()))
    for k in sorted(keys):
        have = [s for s in SDKS if k in models[s].types]
        if len(have) < len(SDKS):
            name = next(models[s].types[k].name for s in have)
            f.add("type", name, f"missing in {', '.join(s for s in SDKS if s not in have)}", [s for s in SDKS if s not in have])


def member_label(mk: tuple) -> str:
    kind, is_async, k = mk
    return f"{k}{'Async' if is_async else ''}" if kind == "method" else f"{k} ({kind})"


def enum_keys(models: dict) -> set:
    """Types that are an enum in any SDK: their constants (not their members) are compared by check_enums."""
    return {k for sdk, m in models.items() for k, t in m.types.items() if enum_shape(sdk, t)}


def check_members(models: dict, f: Findings) -> None:
    skip = enum_keys(models)
    modules = [("", "<module>", {s: models[s].module for s in SDKS})]
    # A type missing from an SDK is a `type` finding of its own; it must not hide the differences among the SDKs that have it.
    names = collections.Counter(k for m in models.values() for k in m.types)
    common = {k for k, n in names.items() if n >= 2} - skip
    types = [(k, next(m.types[k].name for m in models.values() if k in m.types), {s: models[s].types[k] for s in SDKS if k in models[s].types})
             for k in sorted(common)]
    for tkey, tname, per in modules + types:
        keys = set().union(*(t.members for t in per.values()))
        for mk in sorted(keys):
            have = {s: t.members[mk] for s, t in per.items() if mk in t.members}
            feature = f"{tname}.{member_label(mk)}"
            if len(have) < len(per):
                f.add("member", feature, f"missing in {', '.join(s for s in per if s not in have)}", [s for s in per if s not in have])
                continue
            single = {}
            for s, m in have.items():
                if len(m.sigs) > 1 and (mk[0] != "field" or len({x.ret for x in m.sigs}) > 1):  # a property's getter and setter are one field
                    f.add("overload", feature, f"{s} declares {len(m.sigs)} signatures", [s])
                single[s] = m.sigs[0]
            if mk[0] == "field":
                same = lambda a, b: None if eq_cat(a.ret, b.ret) else f"type {a.ret} vs {b.ret}"  # noqa: E731
                gs = groups_of(single, same)
                opts = {s: have[s].optional for s in have}
                if len(set(opts.values())) > 1:
                    f.add("signature", feature, "field optional in " + ", ".join(s for s in per if s in opts and opts[s]) + "; required in "
                          + ", ".join(s for s in per if s in opts and not opts[s]), list(per))
                elif tkey in OPTIONAL_EVERYWHERE_TYPES and not all(opts.values()):
                    f.add("signature", feature, "required in " + ", ".join(s for s in per if s in opts and not opts[s])
                          + " (every member of a generated type must be optional)", list(per))
            else:
                gs = groups_of(single, eq_sig)
            if len(gs) > 1:
                first, other = gs[0], gs[1]
                why = (eq_sig(single[first[0]], single[other[0]]) if mk[0] != "field" else
                       f"type {single[first[0]].ret} vs {single[other[0]].ret}")
                f.add("signature", feature, f"{'/'.join(first)} vs {'/'.join(other)}: {why}", list(per))


def check_async_forms(models: dict, f: Findings) -> None:
    for sdk, model in models.items():
        for t in [*model.types.values(), model.module]:
            for (kind, is_async, k), m in t.members.items():
                if kind != "method":
                    continue
                sig = m.sigs[0]
                label = f"{t.name}.{m.name}"
                iterator = re.search(r"Iterator|Iterable|Generator|Stream|IAsyncEnumerable|AsyncIterable", m.raw[0] if m.raw else "")
                if is_async and not sig.is_async and not iterator:
                    f.add("async-form", label, f"{sdk}: named async but does not return the language's future", [sdk])
                if not is_async and sig.is_async and t.key != "" and k not in ("iter", "aiter", "exit", "aexit", "enter", "aenter"):
                    f.add("async-form", label, f"{sdk}: returns a future but is not named <name>Async", [sdk])
    # a call needs both forms: in every SDK, every IshClient method and any member whose twin exists in some SDK
    for sdk, model in models.items():
        for t in [*model.types.values(), model.module]:
            blocking = {k for (kind, a, k) in t.members if kind == "method" and not a} - PROTOCOL_KEYS
            asynch = {k for (kind, a, k) in t.members if kind == "method" and a} - PROTOCOL_KEYS
            for k in sorted(blocking - asynch):
                if t.key == CLIENT or any(("method", True, k) in o.types.get(t.key, o.module if t.key == "" else sm.TypeInfo("", "")).members
                                         for o in models.values()):
                    f.add("async-form", f"{t.name}.{k}", f"{sdk}: no async form", [sdk])
            for k in sorted(asynch - blocking):
                f.add("async-form", f"{t.name}.{k}", f"{sdk}: no blocking form", [sdk])


def is_call(t: sm.TypeInfo, mk: tuple) -> bool:
    kind, is_async, k = mk
    return kind == "method" and (("method", True, k) in t.members or is_async)


def check_request_shape(models: dict, f: Findings) -> None:
    for sdk, model in models.items():
        for t in [*model.types.values(), model.module]:
            for mk, m in t.members.items():
                if not is_call(t, mk) or m.key in ("close", "exit", "aexit", "iter", "aiter", "enter", "aenter") or t.key == "":
                    continue
                if (t.key == CLIENT and m.key in CLIENT_MEMBERS) or ("stream" in t.key and m.key in STREAM_MEMBERS):
                    continue
                for sig in m.sigs:
                    label = f"{t.name}.{member_label(mk)}"
                    ps = [p for p in sig.params if not p[1].endswith(("handler", "handlers", "handler>")) and p[0] != "client"
                          and not (mk[2] in ("create", "attach", "borrow") and p[1] == t.key + "options")]  # the explicit client and the handlers are what the host serves, not request data
                    named = [p for p in ps if p[1] not in sm.PRIMS and not p[1].startswith(("list<", "map<", "union(", "callable"))
                             and p[1] not in ("json", "inline-object", "generic", "number")]
                    if len(ps) != 1:
                        f.add("request-shape", label, f"{sdk}: takes {len(ps)} parameters ({', '.join(p[0] for p in ps[:4])}"
                              f"{'...' if len(ps) > 4 else ''}), not one typed request object", [sdk])
                    elif not (ps[0][1].endswith("request") or ps[0][1].endswith("options")) or ps[0][1].startswith(("union(", "map<")):
                        f.add("request-shape", label, f"{sdk}: parameter {ps[0][0]!r} is {ps[0][1]}, not a typed request object", [sdk])
                    elif ps[0] not in named and False:
                        pass
                    if (t.key, m.key) in RAW_RESPONSE:
                        pass
                    elif sig.ret in RAW_JSON or sig.ret.startswith(("map<", "list<", "union(")):
                        f.add("request-shape", label, f"{sdk}: returns {sig.ret}, not a typed response", [sdk])
                    if sig.ret == "void" and t.key == CLIENT:
                        f.add("request-shape", label, f"{sdk}: returns nothing, not a typed response", [sdk])


def check_implicit_client(models: dict, f: Findings) -> None:
    for sdk, model in models.items():
        client = model.types.get(CLIENT)
        ops = {k for (kind, a, k) in client.members if kind == "method" and not a} if client else set()
        for (kind, a, k), m in model.module.members.items():
            if kind == "method" and k in ops:
                f.add("implicit-client", f"<module>.{m.name}", f"{sdk}: module-level function {m.name} calls an operation without an explicit client", [sdk])
            if GLOBAL_CLIENT.search(m.name):
                f.add("implicit-client", f"<module>.{m.name}", f"{sdk}: process-global client configuration", [sdk])
        for t in model.types.values():
            for (kind, a, k), m in t.members.items():
                for sig in m.sigs:
                    for p in sig.params:
                        if p[0] == "client" and p[2]:
                            f.add("implicit-client", f"{t.name}.{m.name}", f"{sdk}: parameter client is optional (an explicit client is required)", [sdk])
                takes_request = any(p[1].endswith("request") for sig in m.sigs for p in sig.params)  # an operation named `configure`
                if GLOBAL_CLIENT.search(m.name) and kind != "field" and not takes_request:
                    f.add("implicit-client", f"{t.name}.{m.name}", f"{sdk}: process-global client configuration", [sdk])


def enum_shape(sdk: str, t: sm.TypeInfo) -> str | None:
    """The shape of an enum-like type, or None when the type is not an enum. `open-string` is the required shape."""
    d = t.decl
    if d is None:
        return None
    if sdk == "python":
        if d.type_kind == "enum":
            return "closed-enum"
        if t.constants and any(b.split(".")[-1] == "str" for b in d.bases):
            return OPEN_STRING_SHAPE
    elif sdk == "typescript":
        if "typeof" in d.ret and "keyof" in d.ret:
            return "closed-union"
        if "string & {}" in d.ret and d.type_kind == "alias":
            return OPEN_STRING_SHAPE
    elif sdk == "go":
        if d.type_kind == "alias" and d.ret.strip() == "string":
            return OPEN_STRING_SHAPE
    elif sdk == "csharp":
        if d.type_kind == "enum":
            return "closed-enum"
        if t.constants and ("value" in {k for (_, _, k) in t.members} or any("Value" in r for r in t.raw)):
            return OPEN_STRING_SHAPE
    elif sdk == "java":
        if t.constants:
            of = [m for (kind, a, k), m in t.members.items() if k in ("of", "new", "fromvalue") and any(len(s.params) == 1 and s.params[0][1] == "string" for s in m.sigs)]
            return OPEN_STRING_SHAPE if of else "closed-class"
    elif sdk == "rust":
        if d.type_kind == "record" and t.constants and re.match(r"^(?:Cow<'static, str>|String)$", d.ret.strip()):
            return OPEN_STRING_SHAPE  # `struct X(pub Cow<'static, str>)` with one associated constant per value
        if d.type_kind == "enum" and t.constants:
            return "closed-enum"  # unit variants only: a variant that carries data is not an enum value (sdk_signature_model)
    return None


def check_enums(models: dict, f: Findings) -> None:
    shapes: dict[str, dict] = collections.defaultdict(dict)
    for sdk, model in models.items():
        for k, t in model.types.items():
            s = enum_shape(sdk, t)
            if s:
                shapes[k][sdk] = (s, sorted(set(t.constants)), t.name)
    for k, per in sorted(shapes.items()):
        name = next(iter(per.values()))[2]
        for sdk in SDKS:
            if sdk not in per:
                f.add("enum-shape", name, f"{sdk}: not an enum (an enum in {', '.join(per)})", [sdk])
            elif per[sdk][0] != OPEN_STRING_SHAPE:
                f.add("enum-shape", name, f"{sdk}: {per[sdk][0]}, not an open string-backed value type", [sdk])
        value_sets = {sdk: tuple(per[sdk][1]) for sdk in per}
        if len(set(value_sets.values())) > 1:
            f.add("enum-shape", name, "values differ: " + "; ".join(f"{s}={len(v)}" for s, v in value_sets.items()), list(per))


def check_streams(models: dict, f: Findings) -> None:
    for sdk, model in models.items():
        for k, t in model.types.items():
            members = {mk[2] for mk in t.members if mk[0] == "method" and not mk[1]} | {mk[2] for mk in t.members if mk[0] != "method"}
            if "stream" in k and (members & {"iter", "aiter"} or "result" in members) and not k.endswith(("request", "response", "event", "options")):
                missing = [r for r in STREAM_REQUIRED if r not in members and not (r == "close" and "exit" in members)]
                if missing:
                    f.add("stream-api", t.name, f"{sdk}: lacks {', '.join(missing)}", [sdk])
                extra = sorted(members - set(STREAM_REQUIRED) - {"exit", "aexit", "enter", "aenter", "new"} - STREAM_MEMBERS)
                if extra:
                    f.add("stream-api", t.name, f"{sdk}: extra members {', '.join(extra)}", [sdk])


def callable_sig(sdk: str, t: sm.TypeInfo, model) -> tuple | None:
    d = t.decl
    if d is None:
        return None
    canon = model.canon
    if d.type_kind in ("delegate",):
        return tuple(canon.cat(p.type)[0] for p in d.params), sm.unwrap_result(canon, d.ret)[0]
    if sdk == "typescript" and d.type_kind == "func":
        m = re.search(r"=\s*\((.*)\)\s*=>\s*(.*)$", d.ret)
        if m:
            ps = [re.sub(r"^\w+\??:\s*", "", p) for p in sm.base.split_top(m.group(1))]
            return tuple(canon.cat(p)[0] for p in ps), sm.unwrap_result(canon, m.group(2))[0]
    if sdk == "go" and d.type_kind == "func":
        m = re.match(r"^\s*=?\s*func\((.*?)\)\s*(.*)$", d.ret)
        if m:
            ps = sm.base.go_params(m.group(1))
            return tuple(canon.cat(p.type)[0] for p in ps), sm.unwrap_result(canon, m.group(2))[0]
    if sdk == "python" and d.kind == "const":
        m = re.match(r"^(?:typing\.)?Callable\[\[(.*?)\],\s*(.*)\]$", d.ret)
        if m:
            return tuple(canon.cat(p)[0] for p in sm.base.split_top(m.group(1))), sm.unwrap_result(canon, m.group(2))[0]
        return None
    if sdk == "rust" and d.type_kind == "enum":  # `enum X { Blocking(Arc<dyn Fn(A..) -> Result<R, Error>>), Async(..) }`
        blocking = [r for r in t.raw if r.startswith(f"variant ish.{d.name}::Blocking(")]
        m = re.search(r"\bdyn Fn\(", blocking[0]) if blocking else None
        if m:
            j = sm.rust_close(blocking[0], m.end() - 1)
            ret = re.match(r"^\s*->\s*(.*?)(?:\s*\+\s*Send\b.*)?$", blocking[0][j + 1:].rstrip(")>"))
            ps = sm.rust_split(blocking[0][m.end():j])
            return tuple(canon.cat(p)[0] for p in ps), sm.unwrap_result(canon, ret.group(1) if ret else "")[0]
    if sdk == "java" and d.type_kind == "interface":
        abstract = [m for mk, m in t.members.items() if mk[0] == "method" and not mk[1]]
        if len(abstract) == 1 and abstract[0].sigs:
            s = abstract[0].sigs[0]
            return tuple(p[1] for p in s.params), s.ret
    return None


def check_handlers(models: dict, f: Findings) -> None:
    handler = re.compile(r"(handler|callback)$")
    found: dict[str, dict] = collections.defaultdict(dict)
    for sdk, model in models.items():
        for k, t in model.types.items():
            d = t.decl
            if d is None:
                continue
            python_callable = sdk == "python" and False
            if d.type_kind in ("func", "delegate") or handler.search(k):
                found[k][sdk] = (t, callable_sig(sdk, t, model))
    for k, per in sorted(found.items()):
        name = next(iter(per.values()))[0].name
        for sdk in SDKS:
            if sdk not in per:
                f.add("handler", name, f"{sdk}: no handler type {name}", [sdk])
        sigs = {s: v[1] for s, v in per.items() if v[1] is not None}
        if len(sigs) > 1:
            gs = groups_of(sigs, lambda a, b: None if (len(a[0]) == len(b[0]) and all(map(eq_cat, a[0], b[0])) and eq_cat(a[1], b[1])) else "differs")
            if len(gs) > 1:
                f.add("handler", name, " vs ".join(f"{'/'.join(g)}={sigs[g[0]]}" for g in gs), list(sigs))


def check_errors(models: dict, f: Findings) -> None:
    catalogue = json.loads(ERROR_CODES.read_text(encoding="utf-8"))
    # the classes are the types of `codes` (Rust's) and of `host_codes` (the host-side failures the catalogue defines)
    expected = {"error:" + key(spec["type"]) for spec in (*catalogue["codes"].values(), *catalogue["host_codes"].values())}
    expected.add("error:ish")
    for sdk, model in models.items():
        builtin_bases = {"exception", "baseexception", "runtimeexception", "throwable", "error", "error:ish"}
        classes = {k: t for k, t in model.types.items() if k.startswith("error:")
                   and (k in expected or set(t.bases) & builtin_bases)}
        for k in sorted(expected - set(classes)):
            f.add("error-class", k.split(":")[1], f"{sdk}: no error class for this code type", [sdk])
        for k in sorted(set(classes) - expected):
            f.add("error-class", classes[k].name, f"{sdk}: error class that error-codes.json does not define", [sdk])
        for k, t in sorted(classes.items()):
            if k == "error:ish":
                continue
            others = [b for b in t.bases if b != "error:ish"]
            if others or "error:ish" not in t.bases:
                f.add("error-class", t.name, f"{sdk}: bases {t.bases or ['(none)']}; the only base must be IshError", [sdk])
    root = {s: models[s].types.get("error:ish") for s in SDKS}
    for s, t in root.items():
        if t is None:
            continue
        for need in ("code", "details"):  # `message` is the language exception base's own member
            if not any(mk[2] == need and mk[0] == "field" for mk in t.members):
                f.add("error-class", t.name, f"{s}: root error has no {need}", [s])
        det = [m for mk, m in t.members.items() if mk[2] == "details" and mk[0] == "field"]
        if det and det[0].sigs[0].ret not in ("json", "map<string,json>"):  # details is a JSON object
            f.add("error-class", t.name, f"{s}: details is {det[0].sigs[0].ret}, not JSON", [s])


def run(locks: Path | None = None) -> Findings:
    models = sm.load_models(locks)
    holder_move(models)
    for m in models.values():
        for k in NATIVE_TYPES:
            m.types.pop(k, None)
        root = m.types.get("error:ish")
        for t in m.types.values():  # an error class has the members of the root error it extends (inherited or, in Rust, wrapped)
            if root is not None and t is not root and t.key.startswith("error:") and "error:ish" in t.bases:
                for mk, member in root.members.items():
                    t.members.setdefault(mk, member)
        for t in m.types.values():  # `message` and `cause` are the host language exception base's own members (they are constructor parameters, compared there)
            if t.key.startswith("error:"):
                for mk in [mk for mk in t.members if mk[2] in ERROR_BASE_MEMBERS]:
                    del t.members[mk]
    f = Findings()
    for sdk, m in models.items():
        for p in m.problems:
            f.add("type", p, "lock line does not parse", [sdk])
    for sdk, m in models.items():
        for p in m.construction:
            f.add("construction", p, "construction does not match the getters of the class", [sdk])
    check_types(models, f)
    check_members(models, f)
    check_async_forms(models, f)
    check_request_shape(models, f)
    check_implicit_client(models, f)
    check_enums(models, f)
    check_streams(models, f)
    check_handlers(models, f)
    check_errors(models, f)
    return f


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--examples", type=int, default=6, help="findings printed per rule")
    ap.add_argument("--json", type=Path, help="write every finding to this file")
    ap.add_argument("--locks", type=Path, default=None)
    args = ap.parse_args(argv)
    f = run(args.locks)
    by_rule = collections.defaultdict(list)
    for row in f.rows:
        by_rule[row["rule"]].append(row)
    if args.json:
        args.json.write_text(json.dumps(f.rows, indent=1) + "\n", encoding="utf-8")
    if not f.rows:
        print("SDK signature parity passed: all six SDKs have the same public signatures.")
        return 0
    print(f"SDK signature parity FAILED: {len(f.rows)} findings", file=sys.stderr)
    for rule in sorted(by_rule):
        rows = by_rule[rule]
        print(f"  [{rule}] {len(rows)}", file=sys.stderr)
        for row in rows[: args.examples]:
            print(f"      {row['feature']}: {row['detail']}", file=sys.stderr)
    return 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
