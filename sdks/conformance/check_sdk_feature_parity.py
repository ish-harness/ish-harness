#!/usr/bin/env python3
"""One feature set in every SDK: all six SDKs expose exactly the features the Rust-owned description declares.

(Names, forms and options only. check_sdk_signature_parity.py compares the full signatures: types, optionality, arity, results.)

The authority is sdks/generator/describe/api.json (built from the Rust ABI manifest, operation-schemas.json, facades.json,
error-codes.json and host-callbacks.json by describe/build.py) and describe/runtime.json (the authored runtime shape). Nothing
here names a particular symbol and there is no per-SDK exception. From the description this gate derives, once, the feature list:

  * a TYPE for every public described type (request, response, struct, enum), every public class (api.json `classes`: handle,
    static and value classes), the agent stream, the model chunk sink, and every error class (one per error `type` of
    error-codes.json, plus the base error and a Details type for each class that documents details members);
  * the FIELDS of a described struct (its options), a class's read-only properties and an error's members;
  * the CALLS of a class (every public method of the description, plus `close`), each in a blocking and an async FORM.
    There is no client and no handler table in 0.2.0, so neither has a feature; an operation is reached through its class method
    (check_operation_coverage.py and check_sdk_ops_generated.py check that every operation is reached).

Input: the public API locks (sdks/generator/api/<sdk>.txt, written by sdks/generator/api_lock.py) read through
sdk_signature_model.py, the one canonical model of a lock (names compare case- and separator-insensitively; the async form is the
`Async`/`_async` twin or an `async def`; the language's own async and cancellation primitives are not features).

The gate fails when, for any SDK,
  * a feature of the description is missing (its type, field, call or call form),
  * a public type, field or call exists that the description does not declare (a feature the description lacks).
Each gap prints as `feature / sdk / what differs`.
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import sdk_signature_model as sm  # noqa: E402
from sdk_signature_model import SDKS, key  # noqa: E402

ROOT = sm.ROOT
DESCRIPTION = ROOT / "sdks/generator/describe/api.json"
RUNTIME = ROOT / "sdks/generator/describe/runtime.json"
ENUM_VALUE = {"value", "asstr"}
# an open enum is built from its string where the language needs a factory (Java `of`, like the record constructor it replaces)
ENUM_CALLS = ENUM_VALUE | {"of"}
ERROR_CODES = ROOT / "crates/ish-core/schemas/error-codes.json"
# A language's own async / cancellation primitive or value wrapper: not part of the described API (see sdk_signature_model.py).
NATIVE_TYPES = {"async", "blocking", "boxfuture", "cancellation", "cancellationtoken", "float", "json"}
# The static holder classes of C# and Java stand for the module of the others.
HOLDERS = {"csharp": "functions", "java": "functions"}


def pascal(name: str) -> str:
    return "".join(w[:1].upper() + w[1:] for w in name.split("_"))


class Feature:
    """One expected declaration: a type, or a member (`kind`) of a type; calls have blocking and async forms."""

    def __init__(self, owner: str, kind: str, name: str = "") -> None:
        self.owner, self.kind, self.name = owner, kind, name

    def label(self) -> str:
        return f"{self.owner}.{self.name}" if self.name else self.owner


def expected(description: dict, runtime: dict, codes: dict) -> dict[str, dict]:
    """The feature list of the description: {type key: {"name": str, "fields": set, "calls": set, "exact": bool}}.

    `exact` types have no member beyond those listed (every member of the SDK's type is a feature the description declares);
    the others (facades, the client) list the members the description requires and allow the language's own protocol members.
    """
    types: dict[str, dict] = {}

    def type_key(name: str) -> str:
        # the model's rule: a type named <X>Error / <X>Exception is the error class X
        for suffix in ("Exception", "Error"):
            if name.endswith(suffix) and len(name) > len(suffix):
                return "error:" + key(name[: -len(suffix)])
        return name[:6] + key(name[6:]) if name.startswith("error:") else key(name)

    def add(name: str, *, fields=(), calls=(), exact=True) -> None:
        entry = types.setdefault(type_key(name), {"name": name, "fields": set(), "calls": set(), "exact": exact})
        entry["fields"] |= {key(f) for f in fields}
        entry["calls"] |= {key(c) for c in calls}
        entry["exact"] = entry["exact"] and exact
        entry.setdefault("allow", set())
        entry.setdefault("allow_calls", set())
        entry.setdefault("once", set())  # calls that have no async twin (a constructor from a string, a sink's send)

    for name, t in description["types"].items():
        if not t.get("public", True):  # a request-API descriptor (ToolDescriptor, HostSubagentDescriptor ...) is kernel-only
            continue
        # a member the class that holds the handle fills (`render: filled`, `shown: false`) is not caller-facing: no SDK has it
        fields = [f["name"] for f in t.get("fields", []) if f.get("render") != "filled"] if t.get("kind") == "struct" else []
        add(name, fields=fields + (["extra"] if t.get("extra") == "send" else []))
        # contract section 23: `extra` is a member only of an open type the caller builds (`extra: "send"`); a type that only keeps unknown members
        # (`"keep"`) must NOT declare it, and a closed type has none, so `extra` is expected exactly where api.json says "send"
        if t.get("string_shorthand"):  # a type that may be given as one string has the constructor from that string (ModelConfig.from_name)
            types[type_key(name)]["calls"].add(key("from_" + t["string_shorthand"]))
            types[type_key(name)]["once"].add(key("from_" + t["string_shorthand"]))
        if t.get("kind") == "enum":  # an enum is an open string-backed value type: its string is `value` / `as_str` (a plain string where the language has no wrapper)
            types[type_key(name)]["fields"] |= set()
            types[type_key(name)]["allow"] = ENUM_VALUE
            types[type_key(name)]["allow_calls"] = ENUM_CALLS
    # 0.2.0 has no client and no handler table: the public surface is the classes. Every public class has every public method of
    # the description (a blocking and an async form each), and every read-only property.
    for name, cls in description["classes"].items():
        if cls.get("internal") or cls["kind"] == "stream":
            if cls["kind"] == "stream" and not cls.get("internal") and name != runtime["streams"]["type"]:
                # a second stream type (SessionEventStream): the runtime stream's rule, with its own methods
                add(name, calls=[m["name"] for m in cls["methods"]] + ["close"], exact=False)
            continue
        calls = [m["name"] for m in cls["methods"] if not m.get("internal")]
        if cls.get("close"):
            calls.append("close")
        add(name, calls=calls, exact=False)
        # the options of an eager handle's constructor: declared by the SDKs whose host-ergonomics row has an options type (not Python and C#)
        if cls["kind"] == "handle" and cls.get("constructible") and (cls.get("creator") or {}).get("kind") in ("operation", "entry"):
            optional = [m["name"] for m in cls.get("members", []) if not m.get("positional") and not m.get("host")]
            if optional:
                init = f"{name}Options" + ("Init" if f"{name}Options" in description["types"] else "")
                add(init, fields=optional, exact=False)
                types[type_key(init)]["only"] = {"typescript", "go", "rust", "java"}
        if cls.get("is_async") and cls.get("extends"):
            # AsyncTool / AsyncSubagent: Go and Rust have no second type, the base type's `IsAsync` member makes the same struct the async one
            # (docs/design simple-agent-api, tool value classes); every other SDK has the type itself.
            types[type_key(name)]["same_struct_as"] = (type_key(cls["extends"]), "isasync")
        # a read-only property is one declaration, as a field or as a call (TypeScript has no async getter, so `name()` / `nameAsync()`)
        properties = [p["name"] for p in cls["properties"]]
        types[type_key(name)]["calls"] |= {key(p) for p in properties}
        types[type_key(name)]["once"] |= {key(p) for p in properties}
    # A method's host members (its cancellation, its required and optional functions) travel as members of the language's options type
    # where the language has one (Go, Java, Rust, TypeScript): such a field of the method's request type is that host member, which
    # the description lists on the method (`params` / `options.host`), not on the type.
    for cls in description["classes"].values():
        for m in (*cls["methods"], *cls.get("internal_methods", ())):
            if m.get("request") and (host := [p.get("name", p["kind"]) for p in (*m["params"], *m["options"]["host"]) if p["kind"] in ("function", "cancellation")]
                                     + (["cancellation"] if m.get("cancellable") else [])) and type_key(m["request"]) in types:
                types[type_key(m["request"])]["allow"] = set(types[type_key(m["request"])].get("allow", ())) | {key(h) for h in host}
    add(runtime["streams"]["type"], calls=[m["name"] for m in runtime["streams"]["methods"]], exact=False)
    # a function that takes a chunk sink (the model function) gets the one sink type
    if any(p["type"]["k"] == "chunk_sink" for h in runtime["functions"]["kinds"].values() for p in h["params"]):
        add("ModelChunks", calls=["send"], exact=False)
        types["modelchunks"]["once"].add("send")
    add("error:" + description["errors"]["base"].removesuffix("Error"), exact=False)
    for cls, spec in description["errors"]["classes"].items():
        add("error:" + cls, exact=False)
        if spec.get("details"):
            add(cls + "Details", fields=list(spec["details"]), exact=False)
    return types


def present(model: sm.Model) -> dict[str, dict]:
    """What one SDK declares, in the same shape as expected()."""
    out: dict[str, dict] = {}
    for k, t in model.types.items():
        entry = {"name": t.name, "fields": set(), "calls": {}}
        for (kind, is_async, mk), member in t.members.items():
            if kind == "field":
                entry["fields"].add(mk)
            elif kind == "method":
                entry["calls"].setdefault(mk, set()).add("async" if is_async else "blocking")
        out[k] = entry
    return out


def gaps_for(sdk: str, want: dict, have: dict, protocol: set) -> list[str]:
    gaps: list[str] = []
    for k, spec in sorted(want.items()):
        if spec.get("only") and sdk not in spec["only"]:
            continue
        got = have.get(k)
        if got is None and sdk in ("go", "rust") and "same_struct_as" in spec:
            base, member = spec["same_struct_as"]
            if member in have.get(base, {}).get("fields", ()):
                continue
        if got is None:
            gaps.append(f"{spec['name']} / {sdk} / type missing")
            continue
        for f in sorted(spec["fields"] - got["fields"]):
            gaps.append(f"{spec['name']}.{f} / {sdk} / field missing")
        for c in sorted(spec["calls"]):
            forms = got["calls"].get(c, set())
            if c in spec["once"]:  # one declaration, as a call or a property
                if not forms and c not in got["fields"]:
                    gaps.append(f"{spec['name']}.{c} / {sdk} / missing")
                continue
            for form in ("blocking", "async"):
                if form not in forms:
                    gaps.append(f"{spec['name']}.{c} / {sdk} / {form} form missing")
        if spec["exact"]:
            for f in sorted(got["fields"] - spec["fields"] - spec["allow"]):
                gaps.append(f"{spec['name']}.{f} / {sdk} / field not in the description")
            for c in sorted(set(got["calls"]) - spec["calls"] - protocol - spec["allow_calls"]):
                gaps.append(f"{spec['name']}.{c} / {sdk} / call not in the description")
    for k in sorted(set(have) - set(want)):
        gaps.append(f"{have[k]['name']} / {sdk} / type not in the description")
    return gaps


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--locks", type=Path, default=sm.LOCKS)
    ap.add_argument("--only", metavar="SDK", help="report only one SDK")
    args = ap.parse_args(argv)
    description = json.loads(DESCRIPTION.read_text(encoding="utf-8"))
    runtime = json.loads(RUNTIME.read_text(encoding="utf-8"))
    codes = json.loads(ERROR_CODES.read_text(encoding="utf-8"))["codes"]
    want = expected(description, runtime, codes)
    models = sm.load_models(args.locks)
    if set(models) != set(SDKS):
        raise ValueError("API locks must include every SDK")
    for sdk, model in models.items():
        if not model.types or not any(t.members for t in model.types.values()):
            raise ValueError(f"{sdk}: API lock contains no types or members")

    failures: list[str] = []
    for sdk in SDKS:
        model = models[sdk]
        if sdk in HOLDERS:
            holder = model.types.pop(HOLDERS[sdk], None)
            if holder:
                model.module.members.update(holder.members)
        for native in NATIVE_TYPES:
            model.types.pop(native, None)
        if sdk == "python":
            ok, problems = sm.verified_private_options((args.locks / "python.txt").read_text(encoding="utf-8"), description)
            for k in [k for k, t in model.types.items() if t.name in ok]:
                model.types.pop(k)  # the ruled form of a method's options, verified against api.json (not exempted by its name)
            failures += [f"{p.split(':')[0]} / python / private options type is not verified: {p.split(': ', 1)[1]}" for p in problems]
        have = present(model)
        failures += [g for g in gaps_for(sdk, want, have, sm.SCOPE_PROTOCOL | {"iter", "aiter"}) if not args.only or f"/ {args.only} /" in g]
    for line in failures:
        print(line)
    print(f"sdk feature parity: {len(want)} described types, {len(failures)} gaps", file=sys.stderr)
    return 1 if failures else 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
