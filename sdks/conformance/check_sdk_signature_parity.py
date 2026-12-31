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
  construction    an eager handle's constructor: the required members, then one options value (`<Type>Options`: TypeScript, Go, Rust, Java; Python
                  `**options` and C# optional parameters declare none), no `with<Member>` on the handle; a Java value class's construction by getters;
                  the TypeScript class of a value type with a string shorthand: `constructor(members?: <Type>)`
  request-shape   (1) a described method that does not take its required members positionally in required_order, then one options value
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
import dataclasses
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
OPEN_STRING_SHAPE = "string-enum"  # 0.2.0: an enum takes its strings in every language (design rule 18): Python `Literal`, TypeScript string union, Go string type with
# untyped constants, C#/Java/Rust a string-backed value type with the constants; a closed language enum (Python `Enum`, C# `enum`, Rust variants) is the other shape
# The members runtime.json itself prescribes (the stream's next/demand/result/close) have their own decided shape, so the request/response
# rule does not apply to them. 0.2.0 has no client: CLIENT names the removed 0.1.x type (`IshClient`) so that a public type of that name,
# or a `client` parameter, a process-global client or a module function wrapping an operation, is still found (check_implicit_client).
RUNTIME = json.loads((ROOT / "sdks/generator/describe/runtime.json").read_text(encoding="utf-8"))
CLIENT = key("IshClient")
STREAM_MEMBERS = {m["name"] for m in RUNTIME["streams"]["methods"]}
# A stream the description gives no `result` (the session's event log has no run to answer): its key, so `result` is not required of it.
STREAMS_WITHOUT_RESULT = {
    key(name) for name, cls in json.loads((ROOT / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))["classes"].items()
    if cls["kind"] == "stream" and not any(m["name"] == "result" for m in cls["methods"])
}
# The operations whose Rust response is not an object (the description gives them no response type): the SDK returns the raw JSON value
# in every language (a wrapper type would be an SDK-only type). The class methods that run such an operation.
DESCRIPTION = json.loads((ROOT / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))
PUBLIC_CLASSES = {name: c for name, c in DESCRIPTION["classes"].items() if not c.get("internal")}
RAW_RESPONSE = {(key(cls), key(m["name"])) for cls, c in PUBLIC_CLASSES.items() for m in c["methods"] if m["response"] is None}
CLIENT_MEMBERS: set[str] = set()
OPTIONAL_EVERYWHERE_TYPES = (
    {key(name) for name, t in DESCRIPTION["types"].items() if t.get("kind") == "struct"}
    | {key(name + "Options") for name in PUBLIC_CLASSES}
    | {key(cls + "Details") for cls, spec in DESCRIPTION["errors"]["classes"].items() if spec.get("details")}
    | {key("Agent")}  # the agent is a value built from its members: its callbacks and lists start empty, so each may be left out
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


HOST_PARAMS = {"options", "overrides", "cancellation"}


def required_params(sig: sm.Sig) -> list:
    """The leading required parameters: the trailing optional ones (C# spreads the option members as optional parameters) and the host
    parameters are the options form that `check_request_shape` compares against api.json."""
    params = [p for p in sig.params if p[0] not in HOST_PARAMS]
    while params and params[-1][2]:
        params.pop()
    return params


def eq_sig(a: sm.Sig, b: sm.Sig) -> str | None:
    """None when two canonical signatures agree, otherwise the first difference."""
    # The options value and the host `cancellation` are spelled per language by the host-ergonomics table (a trailing options value in
    # Python/TypeScript/Java, spread optional parameters in C#, a builder or `With` form in Go and Rust): `check_request_shape` compares
    # them against api.json, so the required members are what is compared here.
    pa_all, pb_all = (required_params(x) for x in (a, b))
    if len(pa_all) != len(pb_all):
        return f"arity {len(pa_all)} vs {len(pb_all)}"
    for i, (pa, pb) in enumerate(zip(pa_all, pb_all)):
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


def is_tool_kind(models: dict, sdk: str, tkey: str) -> bool:
    """`AsyncTool` / `AsyncSubagent` are `ish.Tool{..., IsAsync: true}` in Go (host-ergonomics table, "Tool kinds"): the type of an asynchronous kind
    is not declared where the SDK's base type holds the `is_async` flag. The kind is the class api.json says extends the base."""
    base = next((key(c["extends"]) for n, c in DESCRIPTION["classes"].items() if key(n) == tkey and c.get("extends")), None)
    return sdk == "go" and base is not None and ("field", False, "isasync") in getattr(models[sdk].types.get(base), "members", {})


def check_types(models: dict, f: Findings) -> None:
    keys = set().union(*(m.types for m in models.values())) - set(EAGER_OPTIONS)  # an options type is `check_construction`'s: only four SDKs declare one
    for k in sorted(keys):
        have = [s for s in SDKS if k in models[s].types]
        have += [s for s in SDKS if s not in have and is_tool_kind(models, s, k)]
        if len(have) < len(SDKS):
            name = next(models[s].types[k].name for s in have if k in models[s].types)
            f.add("type", name, f"missing in {', '.join(s for s in SDKS if s not in have)}", [s for s in SDKS if s not in have])


def member_label(mk: tuple) -> str:
    kind, is_async, k = mk
    return f"{k}{'Async' if is_async else ''}" if kind == "method" else f"{k} ({kind})"


def enum_keys(models: dict) -> set:
    """Types that are an enum in any SDK: their constants (not their members) are compared by check_enums."""
    return {k for sdk, m in models.items() for k, t in m.types.items() if enum_shape(sdk, t)}


def positional_in_python(tkey: str, field: str) -> bool:
    """True when `field` of the request type `tkey` is one the described methods taking that type as their options pass positionally
    (api.json `params`): Python spells the request as `**options: Unpack[XRequest]` (host-ergonomics table), so those are not its keys."""
    for cls in DESCRIPTION["classes"].values():
        for method in cls["methods"]:
            if key(method.get("request") or "") == tkey and field in required_members(method):
                return True
    return False


CLASS_MEMBERS = {key(n): {key(m["name"]) for m in c.get("members", [])} for n, c in DESCRIPTION["classes"].items()}
HANDLE_FIELDS = {key(n): {key(c.get("handle_field") or "handle"), key(n) + "handle"} for n, c in DESCRIPTION["classes"].items()}
HOST_MEMBER_FIELDS = {"cancellation"}
# The optional functions of a described call (`engine`, `fallback`, `status_lookup`; api.json `options.host`, kind `function`): a host-side named
# option of the call (design rule 23: a keyword-only parameter in Python, a key of the options object in TypeScript, a named parameter in C#),
# a member of the request value in Go, Java and Rust. The request type of the call holds it only where the language has no named options.
HOST_FUNCTION_OPTIONS = {(key(m["request"]), key(h["name"])) for c in DESCRIPTION["classes"].values() for m in c["methods"] if m.get("request")
                         for h in m.get("options", {}).get("host", []) if h.get("kind") == "function"}
NAMED_OPTION_SDKS = ("python", "typescript", "csharp")
ERROR_BASE_FIELDS = {"code", "type", "details", "rawdetails", "message", "cause"}
PY_TS_CONSTRUCTED = ("python", "typescript")  # keyword arguments / an object literal: a class's members are its constructor's, not separate fields
# A handle a caller constructs directly is built EAGERLY (0.2.1): the constructor runs the creator and can fail. Its described members are the
# constructor's input in every SDK, not separate fields: Python keyword arguments, C# optional named parameters, and in TypeScript, Go, Rust and Java the
# members of its `<Type>Options` (required members stay positional and first). `check_construction` verifies that; the members are not compared as fields.
OPTIONS_SDKS = ("typescript", "go", "rust", "java")  # declare `<Type>Options`; Python and C# take the members directly (host-ergonomics table)


EXTRA = {key(n): t.get("extra") for n, t in DESCRIPTION["types"].items()}
CLASS_MEMBERS_ALL = {key(n) for n in DESCRIPTION["classes"]}


def options_name(cname: str) -> str:
    """The options type of an eager handle: `<Type>Options`, `<Type>OptionsInit` when `<Type>Options` is already a schema type (`HttpServerOptions`).
    The rule is generic (a name collision with a type of the description), never a per-type exception."""
    return cname + "OptionsInit" if cname + "Options" in DESCRIPTION["types"] else cname + "Options"


# Handles a caller constructs directly: kind `handle`, `constructible`, created by an operation or an entry point (api.json `classes`).
# Handles a factory or a call returns (`constructible` false: streams, runs) keep their factories and are not in this table.
EAGER = {key(n): c for n, c in DESCRIPTION["classes"].items()
         if c.get("kind") == "handle" and c.get("constructible") and (c.get("creator") or {}).get("kind") in ("operation", "entry") and not c.get("internal")}
EAGER_OPTIONS = {key(options_name(n)): key(n) for n, c in DESCRIPTION["classes"].items() if key(n) in EAGER and any(not m.get("positional") for m in c.get("members", []))}


# The value types a text stands for too (api.json `string_shorthand`): classes with `fromName` in every SDK.
SHORTHAND = {key(_n): _n for _n, _t in DESCRIPTION["types"].items() if _t.get("string_shorthand")}


def excused(sdk: str, tkey: str, mk: tuple) -> bool:
    """True when `sdk` legitimately has no declared member `mk` on type `tkey`, by a rule of the approved design and api.json:
    - the cancellation of a call is a host member passed beside the options, not a key of the request value (host-ergonomics table);
    - Python's request TypedDicts are the keyword-only options: members the method takes positionally are not keys;
    - a class's described members are constructor members in Python (keyword arguments) and TypeScript (object literal), and in every SDK for an
      eager handle (C# optional parameters, the `<Type>Options` of TypeScript, Go, Rust and Java): `check_construction` verifies them there;
    - a class's handle, by the exact names of HANDLE_FIELDS, is private state, not a described member (a lock that declares one is a finding
      of check_members: a public line is no private state);
    - the members of an error class are the `error-class` rule's (Rust's errors are one enum with typed variants)."""
    kind, _, k = mk
    if kind == "field" and k == "extra" and EXTRA.get(tkey) != "send":
        return True  # contract section 23: only `extra: "send"` types declare `extra`; where an SDK declares it on a "keep" type, feature parity reports it
    if kind == "ctor" and sdk == "go" and tkey not in EAGER:
        return True  # a Go value class is a struct literal (design rule 4); only an eager handle has a Go constructor, `NewType`, which is compared
    if kind == "field" and k in HOST_MEMBER_FIELDS:
        return True
    if kind == "field" and sdk in NAMED_OPTION_SDKS and (tkey, k) in HOST_FUNCTION_OPTIONS:
        return True
    if kind == "field" and k == "extra" and EXTRA.get(tkey) == "keep":
        return True  # api.json `extra: "keep"`: a response type keeps its unknown members to round-trip; `extra` is not a signature member
    if kind == "field" and k in HANDLE_FIELDS.get(tkey, ()) and tkey in CLASS_MEMBERS_ALL:
        return True  # a class's lazily created handle (and the handle ids that reach it) is private state
    if kind == "field" and tkey.startswith("error:") and k in ERROR_BASE_FIELDS:
        return True
    if kind == "field" and sdk == "python" and positional_in_python(tkey, k):
        return True
    if kind == "field" and (sdk in PY_TS_CONSTRUCTED or tkey in EAGER) and k in CLASS_MEMBERS.get(tkey, ()):
        return True
    return False


FIELD_RENDER = {}
FIELD_DIRECTION = {}
EXTRA = {key(_n): _t.get("extra") for _n, _t in DESCRIPTION["types"].items() if _t.get("kind") == "struct"}  # "send" | "keep" | None (api.json)
for _n, _t in DESCRIPTION["types"].items():
    for _f in _t.get("fields", []):
        FIELD_RENDER[(key(_n), key(_f["name"]))] = _f.get("render")
        FIELD_DIRECTION[(key(_n), key(_f["name"]))] = _t.get("direction")


def optionality_deviations(tkey: str, field: str, optional: dict) -> list:
    """(sdk, optional?) for each SDK whose field optionality differs from what api.json's `render` and the host-ergonomics table prescribe:
    `optional` members are optional everywhere; `plain` members are optional where absence is a null (Python, TypeScript, C#, Java) and
    plain values in Go and Rust (zero means absent); `required` members of data the SDK returns are required where the language can say so (Python, TypeScript, Go, Rust; a request's
    required members are the method's positional parameters, so its keys are optional); C# and Java annotate nullability instead (nullable getters / `T?`), so they are not held to it. Members the description does not
    carry (class state, error fields) are not compared."""
    render = FIELD_RENDER.get((tkey, field))
    if render in (None, "filled"):
        return []
    out = []
    for sdk, opt in optional.items():
        if render == "optional" and not opt:
            out.append((sdk, False))
        elif render == "plain" and sdk in ("python", "typescript", "csharp", "java") and not opt:
            out.append((sdk, False))
        elif render == "required" and sdk in ("python", "typescript", "go", "rust") and opt and FIELD_DIRECTION.get((tkey, field)) != "request":
            out.append((sdk, True))
    return out


def construction_form(tkey: str, mk: tuple, keys: set) -> bool:
    """A member that is how a value is constructed, not part of the described API: Rust's zero-argument `new` (the builder entry),
    a builder/`With` setter `with<member>` (Java, Rust) and Go's `<method>With` form of a method that takes options."""
    kind, is_async, k = mk
    if kind == "method" and k.startswith("with") and (tkey in DESCRIBED or tkey in EAGER_OPTIONS):
        return True
    base = re.sub(r"with(async)?$", lambda m: m.group(1) or "", k)
    return kind == "method" and base != k and (kind, is_async, base) in keys


DESCRIBED = {key(n) for n in (*DESCRIPTION["types"], *DESCRIPTION["classes"])}


def go_pulls(t: sm.TypeInfo) -> bool:
    """Go iterates a stream with `Next()` / `NextAsync()` (host-ergonomics table, "Stream iteration"): a Go stream that declares both has the
    asynchronous iteration the others spell `aiter`."""
    return all(pull in t.members for pull in (("method", False, "next"), ("method", True, "next")))


def pulls_instead(sdk: str, t: sm.TypeInfo, mk: tuple) -> bool:
    return sdk == "go" and mk[2] == "aiter" and mk[0] in ("field", "method") and go_pulls(t)


def inherits(model: sm.Model, t: sm.TypeInfo, mk: tuple) -> bool:
    """A Python subclass without its own `__init__` is built by its base's (`AsyncTool(Tool)`)."""
    return model.sdk == "python" and mk == ("ctor", False, "new") and any(("ctor", False, "new") in getattr(model.types.get(b), "members", {}) for b in t.bases)


# The value classes whose constructor may be called without the function (api.json: a positional host function that is not required).
OMISSIBLE = {key(n): key(m["name"]) for n, c in DESCRIPTION["classes"].items() for m in c.get("members", [])
             if m.get("positional") and (m.get("host") or {}).get("kind") == "function" and not m["required"]}


def omissible_constructors(models: dict, tkey: str, have: dict, feature: str, f: Findings) -> dict:
    """A constructor whose function may be left out, in each language's form: Python, TypeScript and C# an optional parameter; Java a second
    constructor without it (the model reads the pair as an optional parameter; `java_construction` requires the pair itself); Rust `new` with the function and `Default` as the form without it (Go builds the value as a struct literal). Each form
    is verified here, and what is returned is one signature per SDK, the function optional, for the comparison among them."""
    function = OMISSIBLE[tkey]
    out = {}
    for sdk, member in have.items():
        full = max(member.sigs, key=lambda s: len(s.params))
        names = [p[0] for p in full.params]
        if function not in names:
            f.add("signature", feature, f"{sdk}: the constructor does not take {function!r}", [sdk])
            continue
        at = names.index(function)
        if sdk == "rust":
            ok, form = len(member.sigs) == 1 and not full.params[at][2] and models[sdk].types[tkey].has_default, "`new` with it and `Default` without it"
        else:
            form = "a second constructor without it" if sdk == "java" else "an optional parameter"
            ok = len(member.sigs) == 1 and full.params[at][2]
        if not ok:
            f.add("signature", feature, f"{sdk}: leaving {function!r} out is spelled by {form}", [sdk])
        params = tuple((*p[:2], True, *p[3:]) if p[0] == function else p for p in full.params)
        out[sdk] = dataclasses.replace(member, sigs=[dataclasses.replace(full, params=params)])
    return out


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
        if tkey in CLASS_MEMBERS_ALL:
            for mk in sorted(keys):
                if mk[0] == "field" and mk[2] in HANDLE_FIELDS.get(tkey, ()) and mk[2] not in CLASS_MEMBERS.get(tkey, ()):
                    shown = [s for s, t in per.items() if mk in t.members]
                    f.add("member", f"{tname}.{member_label(mk)}", f"a class's handle is private state: public in {', '.join(shown)}", shown)
        for mk in sorted(keys):
            if tkey in EAGER_OPTIONS and mk[0] != "field":
                continue  # an options type holds its members as fields; how it is built (Rust's `new`, Java's `with<Member>`) is construction
            if mk == ("ctor", False, "new") and tkey in EAGER:
                continue  # the constructor of an eager handle is compared by `check_construction`, which knows each SDK's form
            if mk == ("ctor", False, "new") and tkey in SHORTHAND and {s for s, t in per.items() if mk in t.members} <= {"typescript", "rust"}:
                continue  # `check_shorthand_values` holds TypeScript to its one form; Rust's `new` is the entry of its builder
            if construction_form(tkey, mk, keys):
                continue  # how a value is built (builder, With form, literal) is the `construction` rule's, not a member of the described API
            have = {s: t.members[mk] for s, t in per.items() if mk in t.members}
            if mk == ("ctor", False, "new") and set(have) <= {"rust"}:
                continue  # Rust's zero-argument `new` of a request or options type is the entry of its builder (host-ergonomics table); Go declaring one is a finding
            feature = f"{tname}.{member_label(mk)}"
            # Python and Rust declare a constructor that takes nothing (`__init__(self)`, `new()`) where C#, Java and TypeScript have the implicit default one;
            # Go's literal is not a constructor, so a Go `NewX()` of a value class stays a finding (an eager handle's `NewX` is `check_construction`'s)
            default_only = mk == ("ctor", False, "new") and set(have) <= {"python", "rust"} and all(not sig.params for m in have.values() for sig in m.sigs)
            absent = [s for s in per if s not in have and not excused(s, tkey, mk) and not pulls_instead(s, per[s], mk) and not inherits(models[s], per[s], mk)
                      and not default_only]
            if absent:
                f.add("member", feature, f"missing in {', '.join(absent)}", absent)
            if mk == ("ctor", False, "new") and tkey in OMISSIBLE:
                have = omissible_constructors(models, tkey, have, feature, f)
            if absent or len(have) < 2:
                continue  # the differences among the SDKs that have it are compared once it is in all of those that must
            single = {}
            for s, m in have.items():
                if len(m.sigs) > 1 and (mk[0] != "field" or len({x.ret for x in m.sigs}) > 1):  # a property's getter and setter are one field
                    f.add("overload", feature, f"{s} declares {len(m.sigs)} signatures", [s])
                single[s] = m.sigs[0]
            if mk[0] == "field":
                same = lambda a, b: None if eq_cat(a.ret, b.ret) else f"type {a.ret} vs {b.ret}"  # noqa: E731
                gs = groups_of(single, same)
                for sdk, bad in optionality_deviations(tkey, mk[2], {s: have[s].optional for s in have}):
                    f.add("signature", feature, f"{sdk}: field is {'optional' if bad else 'required'}; api.json renders it `{FIELD_RENDER[(tkey, mk[2])]}` "
                          f"({'optional' if not bad else 'required'} expected in {sdk})", [sdk])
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


def required_members(method: dict) -> list[str]:
    """The members a described method takes positionally, in Rust's `required_order` (api.json `params`): their keys, in order."""
    return [key(p.get("name") or p["kind"]) for p in method["params"]]


def carried_keys(method: dict) -> set[str]:
    """The request members the class carries for the method (api.json `carried`, contract section 24)."""
    # a call that sends the agent definition itself (`call.members_key`, Agent.start_session) carries that member: the agent is the class
    return {key(c["key"]) for c in method.get("carried", [])} | {key(name) for name in method.get("supplied", [])} | ({key(method["call"]["members_key"])} if method.get("call", {}).get("members_key") else set())


def replaced_keys(method: dict) -> set[str]:
    """The request members the method's positional arguments replace (their wire keys, which may differ from the argument's name: the
    prompt is `user_prompt`) and the one its class's handle fills."""
    keys = {key(p["key"]) for p in method["params"] if p.get("key")}
    handle = (method.get("call") or {}).get("handle_field")
    return keys | ({key(handle)} if handle else set())


def option_members(method: dict) -> set[str]:
    """The keys of the members a method's options value carries (api.json `options`: described members plus host members, and the
    cancellation of a cancellable call)."""
    opts = method.get("options", {})
    names = {key(m["name"]) for m in opts.get("members", [])}
    names |= {key(h.get("name") or h["kind"]) for h in opts.get("host", [])}
    if method.get("cancellable"):
        names.add("cancellation")
    return names


DESIGN_DOC = ROOT / "docs/design/0.2.1-before-after.md"  # the 0.2.0 table (simple-api-before-after.md) is the record of the previous release


def design_options_names() -> dict:
    """The name of a method's options value where the approved design spells one other than `options`: read from the before/after table of the
    current release (DESIGN_DOC), e.g. `Agent.run(prompt, *, cancellation=None, **overrides: Unpack[...])` -> (python, agent, run) = overrides."""
    text = DESIGN_DOC.read_text(encoding="utf-8")
    names = {}
    for cls, method, name in re.findall(r"`(\w+)\.(\w+)\((?:[^`|]|\\\|)*?\*\*(\w+)", text):
        if name != "options":
            names[("python", key(cls), key(method))] = name
    return names


DESIGN_OPTIONS_NAME = design_options_names()
# How each SDK spells "then one options value" (host-ergonomics table): Python `**options`, TypeScript and Java a trailing `options`
# parameter, C# the options members as optional parameters, Go and Rust a separate builder/`With` form that the plain method does not have.
# The SDKs whose options value is the whole request type (design table: Java's request object; Go's `With` and Rust's `_with` forms take it
# as the last argument, which `check_request_shape` does not spell on the plain method): the request keeps every member, and the method's
# positional arguments and the class's carried values replace some of them. For these the options names are a SUBSET of the request's
# members, and the rest must be members the method takes positionally or the class carries.
WHOLE_REQUEST = {"java", "go", "rust"}
# Go and Rust spell the whole-request form as a second method beside the plain one: Go `<Method>With`, Rust `<method>_with` (both key to `<method>with`)
WITH_FORM = {"go", "rust"}
OPTIONS_FORM = {"python": "one", "typescript": "one", "java": "one", "csharp": "spread", "go": "none", "rust": "none"}


def nested_options(model, method: dict) -> tuple[str | None, set[str]]:
    """The struct a method's flat options live in on the wire (api.json `wire_parent`: `options`): its type key and its field keys in
    this SDK. A whole-request SDK may take that struct alone (Go's `With` form) or inside the request (Java), so both spellings are accepted."""
    parents = {o["wire_parent"] for o in method.get("options", {}).get("members", []) if o.get("wire_parent")}
    if not parents or not method.get("request"):
        return None, set()
    request = DESCRIPTION["types"].get(method["request"], {})
    for fld in request.get("fields", []):
        if fld["key"] in parents and fld["type"].get("k") == "type":
            nested = model.types.get(key(fld["type"]["name"]))
            if nested is not None:
                return key(fld["type"]["name"]), {k[2] for k, mem in nested.members.items() if k[0] == "field"}
    return None, set()


def check_request_shape(models: dict, f: Findings) -> None:
    """0.2.0 call shape, derived from api.json (replacing the 0.1.x one-typed-request-per-call rule): every described method takes its
    required members positionally in Rust's `required_order`, then one options value, with the same names and order in all six SDKs."""
    api = DESCRIPTION["classes"]
    for cname, cls in api.items():
        if cls.get("internal"):
            continue
        for method in cls["methods"]:
            if method.get("internal"):
                continue
            expected = required_members(method)
            options = option_members(method)
            # host members (the caller's functions) and the cancellation are named parameters of their own beside the options value
            host = {key(h.get("name") or h["kind"]) for h in method.get("options", {}).get("host", [])} | {"cancellation"}
            mk = key(method["name"])
            for sdk, model in models.items():
                t = model.types.get(key(cname))
                if t is None:
                    continue  # a missing type is a `type` finding
                if sdk in WITH_FORM:
                    for is_async in (False, True):
                        w = t.members.get(("method", is_async, mk + "with"))
                        label = f"{cname}.{method['name']}With{'Async' if is_async else ''}"
                        if w is None:
                            if t.members.get(("method", is_async, mk)) is not None and method.get("options", {}).get("members"):
                                f.add("request-shape", label, f"{sdk}: the method has options but no whole-request form (`With`/`_with`)", [sdk])
                            continue
                        for sig in w.sigs:
                            got = [p[0] for p in sig.params]
                            req = model.types.get(key(method.get("request") or ""))
                            nested_key, nested_fields = nested_options(model, method)
                            if nested_key is not None and len(sig.params) == len(expected) + 1 and got[:len(expected)] == expected and sig.params[-1][1] == nested_key:
                                if (options - host) - nested_fields:
                                    f.add("request-shape", label, f"{sdk}: the options value lacks the options {sorted((options - host) - nested_fields)}", [sdk])
                                continue
                            if got[:len(expected)] != expected or len(sig.params) != len(expected) + 1 or sig.params[-1][1] != key(method.get("request") or ""):
                                f.add("request-shape", label, f"{sdk}: the whole-request form must take the required members ({', '.join(expected) or 'none'}) then the request "
                                      f"`{method.get('request')}`, takes ({', '.join(f'{p[0]}: {p[1]}' for p in sig.params)})", [sdk])
                            elif req is not None:
                                fields = {k[2] for k, mem in req.members.items() if k[0] == "field"} - host - {"extra"}
                                lacks = (options - host) - fields - nested_fields
                                if lacks:
                                    f.add("request-shape", label, f"{sdk}: the request value lacks the options {sorted(lacks)}", [sdk])
                for is_async in (False, True):
                    m = t.members.get(("method", is_async, mk))
                    if m is None:
                        continue  # a missing member is a `member` finding
                    for sig in m.sigs:
                        label = f"{cname}.{method['name']}{'Async' if is_async else ''}"
                        got = [p[0] for p in sig.params]
                        if got[:len(expected)] != expected or any(p[2] for p in sig.params[:len(expected)]):
                            f.add("request-shape", label, f"{sdk}: positional parameters ({', '.join(got[:len(expected) or 3])}) are not the required "
                                  f"members in required_order ({', '.join(expected) or 'none'})", [sdk])
                            continue
                        rest = sig.params[len(expected):]
                        form = OPTIONS_FORM[sdk]
                        if any(not p[2] for p in rest):
                            f.add("request-shape", label, f"{sdk}: a parameter after the required members is required ({', '.join(p[0] for p in rest if not p[2])})", [sdk])
                        elif form == "one" and rest and [p[0] for p in rest if p[0] not in host] != [DESIGN_OPTIONS_NAME.get((sdk, key(cname), mk), "options")]:
                            f.add("request-shape", label, f"{sdk}: after the required members it must take one options value (`{DESIGN_OPTIONS_NAME.get((sdk, key(cname), mk), 'options')}`), takes ({', '.join(p[0] for p in rest)})", [sdk])
                        elif form == "one" and rest and (named := [p for p in rest if p[0] not in host]) and model.types.get(named[0][1]) is not None \
                                and (got_keys := {k[2] for k, mem in model.types[named[0][1]].members.items() if k[0] == "field"} - host - {"extra"} | nested_options(model, method)[1]) \
                                and (bad := ((options - host) - got_keys) if sdk in WHOLE_REQUEST else (got_keys ^ (options - host))):
                            # the members of the options value (its type may be private or unnamed in an SDK) are api.json `options.names`, not its type name
                            f.add("request-shape", label, f"{sdk}: the options value {'lacks' if sdk in WHOLE_REQUEST else 'differs in'} {sorted(bad)}; api.json options.names are {sorted(options - host)}, it carries {sorted(got_keys)}", [sdk])
                        elif form == "one" and sdk in WHOLE_REQUEST and rest and (named := [p for p in rest if p[0] not in host]) and model.types.get(named[0][1]) is not None \
                                and (stray := ({k[2] for k, mem in model.types[named[0][1]].members.items() if k[0] == "field"} - host - {"extra"}) - options - set(expected) - carried_keys(method) - replaced_keys(method) - ({"options"} if nested_options(model, method)[0] else set())):
                            # a whole-request value keeps every member; one that is neither an option, a positional argument nor a carried value is not the request
                            f.add("request-shape", label, f"{sdk}: the request value has members {sorted(stray)} that are neither options, positional arguments nor carried by the class", [sdk])
                        elif form == "none" and rest:
                            f.add("request-shape", label, f"{sdk}: the plain method takes only the required members; options belong to its builder/With form, takes ({', '.join(p[0] for p in rest)})", [sdk])
                        elif form == "spread" and not {p[0] for p in rest} <= options:
                            f.add("request-shape", label, f"{sdk}: optional parameters {sorted({p[0] for p in rest} - options)} are not options members of the description", [sdk])


DESCRIBED_METHODS = {(key(n), key(m["name"])) for n, c in DESCRIPTION["classes"].items() for m in c.get("methods", [])}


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
                # an operation that happens to be named `configure`: api.json describes it as a method of its class (0.2.0 has no client to configure)
                takes_request = any(p[1].endswith("request") for sig in m.sigs for p in sig.params) or (key(t.name), m.key) in DESCRIBED_METHODS
                if GLOBAL_CLIENT.search(m.name) and kind != "field" and not takes_request:
                    f.add("implicit-client", f"{t.name}.{m.name}", f"{sdk}: process-global client configuration", [sdk])


def enum_shape(sdk: str, t: sm.TypeInfo) -> str | None:
    """The shape of an enum-like type, or None when the type is not an enum. `open-string` is the required shape."""
    d = t.decl
    if d is None:
        return None
    if sdk == "python":
        if d.type_kind == "enum":
            return "closed-enum" if any(b.split(".")[-1] in ("Enum", "IntEnum", "StrEnum") for b in d.bases) else OPEN_STRING_SHAPE  # a `Literal[...]` alias
        if t.constants and any(b.split(".")[-1] == "str" for b in d.bases):
            return OPEN_STRING_SHAPE
    elif sdk == "typescript":
        if "typeof" in d.ret and "keyof" in d.ret:
            return "closed-union"
        if d.type_kind == "alias" and ("string & {}" in d.ret or re.fullmatch(r"\s*=?\s*\"[^\"]*\"(?:\s*\|\s*\"[^\"]*\")*\s*", d.ret)):
            return OPEN_STRING_SHAPE  # a string union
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
                required = [r for r in STREAM_REQUIRED if r != "result" or k not in STREAMS_WITHOUT_RESULT]
                missing = [r for r in required if r not in members and not (r == "close" and "exit" in members)
                           and not pulls_instead(sdk, t, ("method", False, r))]
                if missing:
                    f.add("stream-api", t.name, f"{sdk}: lacks {', '.join(missing)}", [sdk])
                with_forms = {f"{name}with" for name in STREAM_MEMBERS} if sdk in WITH_FORM else set()
                extra = sorted(members - set(STREAM_REQUIRED) - {"exit", "aexit", "enter", "aenter", "new"} - STREAM_MEMBERS - with_forms)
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


def wraps_root(sdk: str, k: str, t, rust_variants: set) -> bool:
    """Go and Rust have no class inheritance (host-ergonomics table, error wrappers): a Go error wraps the root `*Error` and answers
    `Unwrap` and `As`, so `errors.As` reaches the root; a Rust error is the variant of the same name of the root `Error` enum."""
    if sdk == "go":
        return t.name in rust_variants
    return t.name.removesuffix("Error") in rust_variants or t.name in rust_variants


def check_construction(models: dict, f: Findings, python_options: dict | None = None) -> None:
    """Eager construction (0.2.1): a handle a caller constructs directly is built by its constructor, which runs the creator and can fail.
    Required members are positional and first, in api.json order, in every SDK; then the optional members as ONE options value, spelled by the SDK's
    host-ergonomics row: Python `**options`, C# optional named parameters, and in TypeScript (optional parameter), Go, Rust and Java (always passed) the
    `<Type>Options` value (`<Type>OptionsInit` where `<Type>Options` is already a schema type). That options type is declared by TypeScript, Go, Rust
    and Java only, with one field per optional member; Python and C# declare none. A handle with no optional member has no options value and no
    options type. The Java handle has no `with<Member>` setter (the setters live on its options class). Each member is taken as the same type in
    every SDK: a parameter's type, or the type of its field in the options type (Python: the `**options` TypedDict)."""
    for tkey, cls in EAGER.items():
        cname = cls["name"]
        members = cls.get("members", [])
        required = [key(m["name"]) for m in members if m.get("positional")]
        optional = [key(m["name"]) for m in members if not m.get("positional")]
        opt = key(options_name(cname))
        feature = f"{cname}.new (ctor)"
        member_types: dict[str, dict[str, str]] = collections.defaultdict(dict)  # member -> {sdk: the type the SDK's constructor takes it as}
        for sdk, model in models.items():
            t = model.types.get(tkey)
            if t is None:
                continue  # a missing type is a `type` finding
            declares = model.types.get(opt)
            if sdk in OPTIONS_SDKS and optional:
                if declares is None:
                    f.add("construction", f"{options_name(cname)}", f"{sdk}: the options type of {cname}'s constructor is not declared", [sdk])
                else:
                    lacks = [k for k in optional if ("field", False, k) not in declares.members]
                    if lacks:
                        f.add("construction", f"{options_name(cname)}", f"{sdk}: the options type lacks the members {lacks}", [sdk])
            elif declares is not None:
                why = "has no optional member" if not optional else "takes its members directly (host-ergonomics table)"
                f.add("construction", f"{options_name(cname)}", f"{sdk}: declares an options type, but {cname} {why}", [sdk])
            for k in (*required, *optional):
                if ("method", False, "with" + k) in t.members:
                    f.add("construction", f"{cname}.with{k}", f"{sdk}: a handle has no `with<Member>` setter; its members are the constructor's (`{options_name(cname)}`)", [sdk])
            ctor = t.members.get(("ctor", False, "new"))
            if ctor is None:
                f.add("construction", feature, f"{sdk}: no constructor (construction runs the creator)", [sdk])
                continue
            if len(ctor.sigs) != 1:
                f.add("overload", feature, f"{sdk} declares {len(ctor.sigs)} constructors", [sdk])
                continue
            params = ctor.sigs[0].params
            names = [p[0] for p in params]
            if sdk == "csharp":
                want = [*required, *optional]
                bad = names != want or any(not p[2] for p in params[len(required):]) or any(p[2] for p in params[:len(required)])
                shape = "the required members, then the optional members as optional parameters"
            elif sdk == "python":
                want = [*required, *(["options"] if optional else [])]
                bad = names != want or (bool(optional) and not params[-1][3])
                shape = "the required members, then `**options`"
            else:
                last = "opts" if sdk in ("go", "rust") else "options"
                want = [*required, *([last] if optional else [])]
                bad = names != want or (bool(optional) and (params[-1][1] != opt or (params[-1][2] != (sdk == "typescript"))))
                shape = (f"the required members, then `{last}: {options_name(cname)}`"
                         + (" (an optional parameter)" if sdk == "typescript" else " (always passed)")) if optional else "the required members only"
            if bad:
                f.add("construction", feature, f"{sdk}: the constructor must take {shape}; takes ({', '.join(f'{p[0]}: {p[1]}' for p in params)})", [sdk])
                continue
            # the type of each member as this SDK takes it: a required member is a parameter; an optional one is a parameter in C#, a field of
            # the `**options` TypedDict in Python, and a field of the options type elsewhere
            for k, p in zip(required, params):
                member_types[k][sdk] = p[1]
            if sdk == "csharp":
                for k, p in zip(optional, params[len(required):]):
                    member_types[k][sdk] = p[1]
            elif optional:
                holder = declares
                if sdk == "python":
                    unpacked = re.search(r"\*\*\w+: Unpack\[(?:types\.)?(\w+)\]", ctor.sigs[0].raw or "")
                    holder = (model.types.get(key(unpacked.group(1))) or (python_options or {}).get(key(unpacked.group(1)))) if unpacked else None
                    if holder is None:
                        f.add("construction", feature, f"{sdk}: the type of `**options` is not a declared TypedDict ({ctor.sigs[0].raw})", [sdk])
                        continue
                for k in optional:
                    field = holder.members.get(("field", False, k)) if holder is not None else None
                    if field is not None:
                        member_types[k][sdk] = field.sigs[0].ret
        # the constructor takes each member as the same type in every SDK (the type normalisation of the method comparison)
        for k, per_sdk in sorted(member_types.items()):
            groups = groups_of(per_sdk, lambda a, b: None if eq_cat(a, b) else f"{a} vs {b}")
            if len(groups) > 1:
                groups.sort(key=len, reverse=True)  # the SDKs outside the largest group are the ones that differ
                described = ", ".join(f"{'/'.join(g)}: {per_sdk[g[0]]}" for g in groups)
                f.add("construction", feature, f"member {k} is taken as different types ({described})", [s for g in groups[1:] for s in g])


def check_shorthand_values(models: dict, f: Findings) -> None:
    """A value type a text stands for too is a class in TypeScript, where every other value type is an object literal: its constructor takes that literal,
    `constructor(members?: <Type>)`, as Python's and C#'s take the members by name. The type must have it (without one JavaScript ignores the members given),
    in this one form."""
    model = models.get("typescript")
    for tkey, name in SHORTHAND.items():
        t = model.types.get(tkey) if model else None
        if t is None:
            continue  # a missing type is a `type` finding
        ctor = t.members.get(("ctor", False, "new"))
        taken = [[(p[0], p[1], bool(p[2])) for p in sig.params] for sig in ctor.sigs] if ctor else []
        if taken != [[("members", tkey, True)]]:
            f.add("construction", f"{name}.new (ctor)", f"typescript: a value type with a string shorthand has the one constructor (members?: {name}); has {taken}", ["typescript"])


def check_errors(models: dict, f: Findings, locks: Path | None = None) -> None:
    catalogue = json.loads(ERROR_CODES.read_text(encoding="utf-8"))
    # the classes are the types of `codes` (Rust's) and of `host_codes` (the host-side failures the catalogue defines)
    expected = {"error:" + key(spec["type"]) for spec in (*catalogue["codes"].values(), *catalogue["host_codes"].values())}
    expected.add("error:ish")
    rust_lock = (locks or sm.LOCKS) / "rust.txt"
    go_lock = (locks or sm.LOCKS) / "go.txt"
    go_text = go_lock.read_text(encoding="utf-8") if go_lock.is_file() else ""
    go_wrapped = {n for n in re.findall(r"^func \w+\.\(\*(\w+)\) Unwrap\(\) error$", go_text, re.M)} & set(re.findall(r"^func \w+\.\(\*(\w+)\) As\(target any\) bool$", go_text, re.M))
    rust_variants = set(re.findall(r"^variant ish\.errors\.Error::(\w+)\(", rust_lock.read_text(encoding="utf-8"), re.M)) if rust_lock.is_file() else set()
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
            if sdk in ("go", "rust"):  # the error wrappers of the host-ergonomics table: no base class, the same catchable root by another means
                if not wraps_root(sdk, k, t, go_wrapped if sdk == 'go' else rust_variants):
                    f.add("error-class", t.name, f"{sdk}: {'does not unwrap to the root error (`Unwrap` and `As`)' if sdk == 'go' else 'is not a variant of the root `Error` enum'}", [sdk])
                continue
            if others or "error:ish" not in t.bases:
                f.add("error-class", t.name, f"{sdk}: bases {t.bases or ['(none)']}; the only base must be IshError", [sdk])
    root = {s: models[s].types.get("error:ish") for s in SDKS}
    for s, t in root.items():
        if t is None:
            continue
        for need in ("code", "rawdetails"):  # `message` is the language exception base's own member
            if ("field", False, need) not in t.members:
                f.add("error-class", t.name, f"{s}: root error has no {need}", [s])
        raw = t.members.get(("field", False, "rawdetails"))
        if raw and raw.sigs[0].ret not in ("json", "map<string,json>"):  # the raw details are a JSON object
            f.add("error-class", t.name, f"{s}: rawdetails is {raw.sigs[0].ret}, not JSON", [s])
    # `details` is the typed record: only the classes whose code documents members have it, never the root error
    undetailed = {"error:ish"} | {"error:" + key(cls) for cls, spec in DESCRIPTION["errors"]["classes"].items() if not spec.get("details")}
    for s, m in models.items():
        for k, t in sorted(m.types.items()):
            if k in undetailed and any(mk[2] == "details" for mk in t.members):
                f.add("error-class", t.name, f"{s}: has details, but no record to type them (the raw object is rawdetails)", [s])


def run(locks: Path | None = None) -> Findings:
    models = sm.load_models(locks)
    if set(models) != set(SDKS):
        raise ValueError("API locks must include every SDK")
    for sdk, model in models.items():
        if not model.types or not any(t.members for t in model.types.values()):
            raise ValueError(f"{sdk}: API lock contains no types or members")

    holder_move(models)
    py_lock = (locks or sm.LOCKS) / "python.txt"
    private_problems: list[str] = []
    python_options: dict = {}
    if py_lock.is_file():
        ok, private_problems = sm.verified_private_options(py_lock.read_text(encoding="utf-8"), DESCRIPTION)
        for k in [k for k, t in models["python"].types.items() if t.name in ok]:
            # Python's private `_<Request>Options`, verified to be a method's options (keys equal api.json), not a type; kept for the member
            # types of the eager constructors that take it as `**options`
            python_options[k] = models["python"].types.pop(k)
    for m in models.values():
        for k in NATIVE_TYPES:
            m.types.pop(k, None)
        root = m.types.get("error:ish")
        for t in m.types.values():  # an error class has the members of the root error it extends (inherited or, in Rust, wrapped)
            if root is not None and t is not root and t.key.startswith("error:") and "error:ish" in t.bases:
                for mk, member in root.members.items():
                    t.members.setdefault(mk, member)
            if ("field", False, "isasync") not in t.members:
                for b in t.bases:
                    if b in ("subagent", "tool") and b in m.types and ("field", False, "isasync") in m.types[b].members:
                        t.members[("field", False, "isasync")] = m.types[b].members[("field", False, "isasync")]
        for t in m.types.values():  # `message` and `cause` are the host language exception base's own members (they are constructor parameters, compared there)
            if t.key.startswith("error:"):
                for mk in [mk for mk in t.members if mk[2] in ERROR_BASE_MEMBERS]:
                    del t.members[mk]
    f = Findings()
    for problem in private_problems:
        f.add("type", problem.split(":")[0], f"python: private options type is not verified: {problem.split(': ', 1)[1]}", ["python"])
    for sdk, m in models.items():
        for p in m.problems:
            f.add("type", p, "lock line does not parse", [sdk])
    for sdk, m in models.items():
        for p in m.construction:
            f.add("construction", p, "construction does not match the getters of the class", [sdk])
    check_types(models, f)
    check_members(models, f)
    check_construction(models, f, python_options)
    check_shorthand_values(models, f)
    check_async_forms(models, f)
    check_request_shape(models, f)
    check_implicit_client(models, f)
    check_enums(models, f)
    check_streams(models, f)
    check_handlers(models, f)
    check_errors(models, f, locks)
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
