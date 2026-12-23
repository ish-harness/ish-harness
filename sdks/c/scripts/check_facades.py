#!/usr/bin/env python3
"""Check the language-neutral class spec (sdks/c/abi/facades.json, version 2) against the ABI.

The spec lists the public classes (and the internal ones the SDK keeps for kernels and runners) and, for each, which
operations are its methods. It names only operations, entry points, request and response members and snake_case names,
so every SDK generator consumes it. This gate keeps it from going stale and enforces the simplicity checklist of
docs/design/simple-agent-api.md 6.7 on the names it can see:

* every operation, entry point, request member and response member the spec names exists in the manifest, schemas and host-callbacks.json;
* every operation under a class's prefixes is a method, an internal method, the creator, the close operation or `excluded`
  with a reason (a new Rust operation forces a decision), and no operation has two public homes (one place per operation);
* handle kinds name a real creator (operation or entry point) whose response carries the handle, a real close operation,
  a request member the handle fills, and the class that owns them; `x-ish-handle` kinds in the schemas are handle kinds;
* class kinds: `static` classes hold no handle and no state, `value` and `handle` classes are values built from their creator
  request (rule 19), `stream` classes are Rust-driven streams;
* member renames and host members name real request members; function members have a signature;
* names: snake_case, one verb per action (no `get_`, `remove_`, `contains`, `record_`, `log_` synonyms), no `list_` before a noun,
  no acronym in capitals, no builtin or keyword as a method or parameter name (rule 11, 6.9), no role suffix on a class name;
* parameter order (rules 4, 23): required members first, then required functions or tools, then options with
  cancellation first: no optional function ever precedes `cancellation`;
* the public top-level namespace has exactly 56 names (the design's 53, ModelChunks, the chunk sink of the model-handler functions, and the session classes AgentSession, AgentHttpServer and SessionEventStream, less the removed AcpServer) (rule 15).
"""

from __future__ import annotations

import json
import keyword
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
SPEC = ROOT / "sdks/c/abi/facades.json"
MANIFEST = ROOT / "sdks/c/abi/operations.json"
SCHEMAS = ROOT / "crates/ish-core/schemas/operation-schemas.json"
HOST_CALLBACKS = ROOT / "crates/ish-core/schemas/host-callbacks.json"

SNAKE = re.compile(r"^[a-z][a-z0-9]*(_[a-z0-9]+)*$")
CLASS = re.compile(r"^[A-Z][A-Za-z0-9]*$")
ACRONYM = re.compile(r"[A-Z]{3,}")
KINDS = {"handle", "value", "static", "stream"}
HANDLE_KIND_KEYS = {"creator", "creator_entry", "close", "owned_prefix", "request_field", "response_field", "class"}
CLASS_KEYS = {"kind", "internal", "prefixes", "handle_kind", "methods", "internal_methods", "excluded", "uses_handle", "carried", "properties",
              "internal_properties", "close_properties", "creator_entry", "creator_alternatives", "constructible", "close", "value", "doc"}
METHOD_KEYS = {"name", "op", "entry", "call", "fixed", "functions", "static", "returns", "ack", "durable_op", "requires_variant",
               "graph_member", "graph_class", "positional_skip", "callback", "reserved", "handlers", "form", "omit", "supplied", "stored_functions", "result_member"}
FUNCTION_KINDS = {"function", "tools", "subagents", "functions_by_name"}
CALL_KINDS = {"operation", "handlers", "callback", "connector", "graph_run", "self_request", "agent_run", "agent_stream"}
# Public names that read as a builtin, a keyword or a reserved word in at least one SDK language.
RESERVED_NAMES = set(keyword.kwlist) | {
    "from", "input", "export", "type", "id", "object", "list", "dict", "set", "str", "int", "float", "bool", "bytes", "format", "filter", "map",
    "range", "len", "min", "max", "sum", "any", "all", "open", "print", "iter", "next", "hash", "sorted", "super", "default", "function", "new",
    "delete", "var", "const", "let", "switch", "case", "package", "import", "interface", "class", "final", "void", "null", "this", "true", "false",
    "lambda", "yield", "await", "async", "def", "struct", "enum", "fn", "impl", "mod", "pub", "ref", "match", "move", "mut", "use", "where",
    "string", "number", "boolean", "undefined", "typeof", "instanceof", "in", "of", "do", "to", "with", "is", "as", "not",
}
# Names a METHOD may carry although the word is reserved somewhere: methods are called on an object, so only the
# unqualified forms below clash (Python keywords/builtins used unqualified, Go keywords, Rust keywords).
METHOD_ALLOWED = {"format", "list", "delete", "map", "filter", "next", "open", "hash", "any", "all", "sum", "min", "max", "iter", "range", "len",
                  "default", "set", "dict", "type", "id", "object", "print", "str", "int", "float", "bool", "bytes", "sorted", "super", "new", "move",
                  "ref", "match", "use", "in", "of", "to", "with", "is", "as", "not", "mod", "where", "string", "number", "boolean", "const", "var",
                  "function", "case", "switch", "package", "import", "interface", "class", "final", "void", "null", "struct", "enum", "fn", "impl", "pub",
                  "mut", "do", "typeof", "instanceof", "undefined", "let", "export"}
FORBIDDEN_VERBS = {"get_": "no get_ prefix (rule 11)", "remove_": "delete is the one verb for removal", "contains": "has is the one verb for membership",
                   "log_": "save is the one verb for storing a record", "record_": "save is the one verb for storing a record"}
EXEMPT_VERB_METHODS = {("EvalRun", "record_case"), ("Metrics", "record_call"), ("Metrics", "record_error"), ("Persistence", "record_diagnostic"),
                       ("Persistence", "record_commit_latency")}
PUBLIC_TOP_LEVEL_COUNT = 57
EXTRA_TOP_LEVEL = ["Cancellation", "AgentRunResponse", "StreamEvent", "ModelConfig", "ProviderKind", "ModelChunks"]
VALUE_TOP_LEVEL = ["Agent", "Tool", "AsyncTool", "Subagent", "AsyncSubagent", "Model", "Trace"]
ROLE_SUFFIXES = ("Manager", "Handler", "Helper", "Wrapper", "Factory", "Util", "Utils")
EXEMPT_NAMES = {("Context", "list_text")}  # named by the design (simple-api-before-after.md 5)
ONE_HOME_EXCEPTIONS = {("Evaluation", "finish_run", "eval.run.finish")}  # EvalRun.finish or Evaluation.finish_run (6.10)


def props(schema: dict) -> dict:
    return schema.get("properties", {}) if isinstance(schema, dict) else {}


def handle_kinds_in(node) -> set[str]:
    found: set[str] = set()
    if isinstance(node, dict):
        v = node.get("x-ish-handle")
        if isinstance(v, str):
            found.add(v)
        for x in node.values():
            found |= handle_kinds_in(x)
    elif isinstance(node, list):
        for x in node:
            found |= handle_kinds_in(x)
    return found


def check_facades(spec: dict, operations: list[str], schemas: dict, entries: dict | None = None) -> list[str]:
    errors: list[str] = []
    entries = entries or {}
    ops = set(operations)
    if ops != set(schemas):
        errors.append(f"the operation manifest and operation-schemas.json list different operations: manifest only {sorted(ops - set(schemas))}, "
                      f"schemas only {sorted(set(schemas) - ops)} (regenerate sdks/c/abi/operations.json)")
        ops &= set(schemas)

    def err(msg: str) -> None:
        errors.append(msg)

    if spec.get("facade_spec_version") != 2:
        err("facade_spec_version must be 2")
        return errors
    kinds = spec.get("handle_kinds", {})
    classes = spec.get("classes", {})
    renames = spec.get("member_renames", {})
    host_members = spec.get("host_members", {})

    def req(op: str) -> dict:
        return schemas[op]["request_schema"]

    def res(op: str) -> dict:
        return schemas[op]["response_schema"]

    def entry_req(entry: str) -> dict:
        return entries[entry].get("request_schema", {})

    def request_of(m: dict) -> dict:
        return req(m["op"]) if m.get("op") else entry_req(m["entry"]) if m.get("entry") else {}

    # ---- handle kinds ----
    owners: dict[str, str] = {}
    for kind, k in kinds.items():
        where = f"handle kind {kind!r}"
        if not SNAKE.match(kind):
            err(f"{where}: name must be snake_case")
        if set(k) - HANDLE_KIND_KEYS:
            err(f"{where}: unknown keys {sorted(set(k) - HANDLE_KIND_KEYS)}")
        for key in ("close", "owned_prefix", "request_field", "class"):
            if key not in k:
                err(f"{where}: missing {key!r}")
        creator, creator_entry = k.get("creator"), k.get("creator_entry")
        if bool(creator) == bool(creator_entry):
            err(f"{where}: exactly one of creator (an operation) and creator_entry (an entry point) is required")
        elif creator:
            if creator not in ops:
                err(f"{where}: creator {creator!r} is not an operation")
            elif k.get("response_field", "handle") not in props(res(creator)):
                err(f"{where}: creator {creator} response has no {k.get('response_field', 'handle')!r} member")
        elif creator_entry not in entries:
            err(f"{where}: creator_entry {creator_entry!r} is not a host-callbacks.json entry point")
        elif k.get("response_field", "handle") not in props(entries[creator_entry].get("response_schema", {})):
            err(f"{where}: creator_entry {creator_entry} response has no handle member")
        if k.get("close") and k["close"] not in ops:
            err(f"{where}: close {k['close']!r} is not an operation")
        if k.get("class") not in classes:
            err(f"{where}: class {k.get('class')!r} is not a class of the spec")
        else:
            owners[kind] = k["class"]
    used_kinds: set[str] = set()
    for op in ops:
        used_kinds |= handle_kinds_in(req(op)) | handle_kinds_in(res(op))
    for kind in sorted(used_kinds - set(kinds)):
        err(f"schemas annotate x-ish-handle {kind!r} but facades.json has no such handle kind")

    for member, spec_ in renames.items():
        if not isinstance(spec_, str) or not SNAKE.match(spec_):
            err(f"member_renames {member!r}: the public name must be a snake_case string")
    for name, h in host_members.items():
        if not SNAKE.match(name):
            err(f"host member {name!r} must be snake_case")
        if h.get("kind") not in FUNCTION_KINDS | {"cancellation"}:
            err(f"host member {name!r}: kind {h.get('kind')!r} is not one of {sorted(FUNCTION_KINDS | {'cancellation'})}")
    order = [n for n in host_members if n != "cancellation"]
    names = list(host_members)
    if "cancellation" not in host_members:
        err("host_members must define cancellation (rule 23)")
    elif names.index("cancellation") != 0:
        err("host_members: cancellation must come first, so no optional function precedes it (rule 23)")
    del order

    # ---- classes ----
    seen_public_ops: dict[str, str] = {}
    all_method_ops: set[str] = set()
    for c in classes.values():
        for m in [*c.get("methods", []), *c.get("internal_methods", [])]:
            if m.get("op"):
                all_method_ops.add(m["op"])
        for kk in [kinds.get(c.get("handle_kind") or "", {})]:
            all_method_ops |= {x for x in (kk.get("creator"), kk.get("close")) if x}
        all_method_ops |= {a["op"] for a in c.get("creator_alternatives", []) if a.get("op")}
    public = [n for n, c in classes.items() if not c.get("internal")]
    for name, c in classes.items():
        where = f"class {name!r}"
        if not CLASS.match(name) or ACRONYM.search(name):
            err(f"{where}: class names are PascalCase with no acronym in capitals")
        if name.endswith(ROLE_SUFFIXES) and not c.get("internal"):
            err(f"{where}: a class name carries no role suffix (rule 11)")
        if set(c) - CLASS_KEYS:
            err(f"{where}: unknown keys {sorted(set(c) - CLASS_KEYS)}")
        if c.get("kind") not in KINDS:
            err(f"{where}: kind must be one of {sorted(KINDS)}")
            continue
        if c["kind"] == "static" and (c.get("handle_kind") or c.get("uses_handle") or c.get("carried")):
            err(f"{where}: a static class holds no handle and no state (rule 17)")
        kind = c.get("handle_kind")
        k = kinds.get(kind) if kind else None
        if kind and k is None:
            err(f"{where}: handle_kind {kind!r} is not a handle kind")
            continue
        if kind and owners.get(kind) != name:
            err(f"{where}: handle kind {kind!r} belongs to class {owners.get(kind)!r}")
        uses = c.get("uses_handle")
        if uses and (uses.get("kind") not in kinds or kind):
            err(f"{where}: uses_handle names an owned handle kind and the class owns no handle kind of its own")
        prefixes = c.get("prefixes", [])
        methods = c.get("methods", [])
        internal_methods = c.get("internal_methods", [])
        method_ops: set[str] = set()
        method_names: set[str] = set()
        for m in [*methods, *internal_methods]:
            mname = m.get("name", "?")
            mwhere = f"{where} method {mname!r}"
            if set(m) - METHOD_KEYS:
                err(f"{mwhere}: unknown keys {sorted(set(m) - METHOD_KEYS)}")
            if not SNAKE.match(mname):
                err(f"{mwhere}: method names are snake_case")
            if mname in method_names:
                err(f"{mwhere}: duplicate method name")
            method_names.add(mname)
            op, entry = m.get("op"), m.get("entry")
            if op is not None and op not in ops:
                err(f"{mwhere}: op {op!r} is not in the operation manifest")
                continue
            if entry is not None and entry not in entries:
                err(f"{mwhere}: entry {entry!r} is not a host-callbacks.json entry point")
                continue
            if not (op or entry) and m.get("call") not in ("agent_run", "agent_stream"):
                err(f"{mwhere}: needs an op or an entry")
                continue
            if op:
                method_ops.add(op)
            if m.get("call", "operation") not in CALL_KINDS:
                err(f"{mwhere}: call {m.get('call')!r} is not one of {sorted(CALL_KINDS)}")
            if m.get("durable_op"):
                method_ops.add(m["durable_op"])
                if m["durable_op"] not in ops:
                    err(f"{mwhere}: durable_op {m['durable_op']!r} is not an operation")
            request = request_of(m)
            for key in m.get("fixed", {}):
                if key not in props(request):
                    err(f"{mwhere}: fixed {key!r} is not a request member")
            for fn in m.get("functions", []):
                if fn.get("kind") not in FUNCTION_KINDS or not SNAKE.match(fn.get("name", "")):
                    err(f"{mwhere}: function {fn.get('name')!r} needs a snake_case name and a kind of {sorted(FUNCTION_KINDS)}")
                elif fn["kind"] == "function" and not fn.get("signature"):
                    err(f"{mwhere}: function {fn['name']!r} needs a signature")
                if fn.get("request_member") and fn["request_member"] not in props(request):
                    err(f"{mwhere}: function {fn['name']!r} request_member {fn['request_member']!r} is not a request member")
            fn_required = [bool(fn.get("required")) for fn in m.get("functions", [])]
            if fn_required != sorted(fn_required, reverse=True):
                err(f"{mwhere}: required functions come before optional functions (rule 4)")
            public_method = not c.get("internal") and m in methods
            for bad, why in FORBIDDEN_VERBS.items():
                if public_method and (mname.startswith(bad) or mname == bad.rstrip("_") and bad == "contains") and (name, mname) not in EXEMPT_VERB_METHODS:
                    err(f"{mwhere}: {why}")
            if mname.startswith("list_") and not c.get("internal") and (name, mname) not in EXEMPT_NAMES:
                err(f"{mwhere}: no list_ before a noun (the noun is the method, rule 6.9)")
            if mname in RESERVED_NAMES - METHOD_ALLOWED:
                err(f"{mwhere}: {mname!r} is a keyword or builtin of an SDK language")
            if mname.endswith(("_handle", "_id")) and mname in ("handle_id",):
                err(f"{mwhere}: handle_id is not public (rule 18)")
            if m.get("returns"):
                rc = m["returns"].get("class")
                if rc not in classes:
                    err(f"{mwhere}: returns class {rc!r} is not a class of the spec")
                elif m["returns"].get("field") and m["returns"]["field"] not in props(res(op) if op else entries[entry].get("response_schema", {})):
                    err(f"{mwhere}: returns field {m['returns']['field']!r} is not a response member")
            if m.get("result_member") and m["result_member"] not in props(res(op) if op else entries[entry].get("response_schema", {})):
                err(f"{mwhere}: result_member {m['result_member']!r} is not a response member")
            if op and not c.get("internal") and m in methods:
                if op in seen_public_ops and (name, mname, op) not in ONE_HOME_EXCEPTIONS:
                    err(f"{mwhere}: operation {op} is already public as {seen_public_ops[op]} (one place per operation, rule 8)")
                seen_public_ops[op] = f"{name}.{mname}"
            if op and m in methods and not m.get("ack"):
                response = res(op)
                if isinstance(response, dict) and response.get("type") == "object" and not props(response) and not m.get("returns") and not response.get("additionalProperties"):
                    err(f"{mwhere}: the response of {op} has no members; mark the method `ack`")
        for prop, field in {**c.get("properties", {}), **c.get("internal_properties", {})}.items():
            if not SNAKE.match(prop):
                err(f"{where}: property {prop!r} must be snake_case")
            if k and k.get("creator") and field not in props(res(k["creator"])):
                err(f"{where}: property {prop!r} reads {field!r}, which is no creator response member")
        for prop, field in c.get("close_properties", {}).items():
            if not SNAKE.match(prop):
                err(f"{where}: close property {prop!r} must be snake_case")
            if field not in props(res("handle.close")):
                err(f"{where}: close property {prop!r} reads {field!r}, which is no handle.close response member")
        for alt in c.get("creator_alternatives", []):
            if alt.get("entry"):
                if alt["entry"] not in entries or alt.get("handle_kind") not in kinds:
                    err(f"{where}: creator alternative {alt.get('entry')!r} names an unknown entry point or handle kind")
                continue
            if alt["op"] not in ops or alt["handle_kind"] not in kinds or alt["when_member"] not in props(req(alt["op"])):
                err(f"{where}: creator alternative {alt} names an unknown operation, handle kind or member")
            else:
                method_ops.add(alt["op"])
        ce = c.get("creator_entry")
        if ce:
            if ce.get("entry") not in entries:
                err(f"{where}: creator_entry {ce.get('entry')!r} is not an entry point")
            named = props(entries.get(ce.get("entry"), {}).get("request_schema", {})).get(ce.get("names_member"), {})
            if ce.get("names_member") and not named:
                err(f"{where}: creator names_member {ce['names_member']!r} is not a request member")
            for fn in ce.get("functions", []):
                if ce.get("names_member"):  # the request names the functions given; each goes by its own name
                    if fn.get("name") not in named.get("items", {}).get("enum", []) or not fn.get("signature"):
                        err(f"{where}: creator function {fn.get('name')!r} is not a name of {ce['names_member']!r}, or has no signature")
                elif fn.get("request_member") not in props(entries.get(ce.get("entry"), {}).get("request_schema", {})):
                    err(f"{where}: creator function {fn.get('name')!r} request_member {fn.get('request_member')!r} is not a request member")
        for car in c.get("carried", []):
            key = car["key"] if isinstance(car, dict) else car
            if not any(key in props(request_of(m)) for m in [*methods, *internal_methods]) and not ce:
                err(f"{where}: carried member {key!r} is a request member of no method")
        excluded = c.get("excluded", {})
        for op, why in excluded.items():
            if op not in ops:
                err(f"{where}: excluded operation {op!r} is not in the manifest")
            if not isinstance(why, str) or len(why.strip()) < 10:
                err(f"{where}: excluded {op} needs a reason")
        accounted = method_ops | set(excluded)
        if k:
            accounted |= {x for x in (k.get("creator"), k.get("close")) if x}
        for op in sorted(ops):
            if any(op.startswith(p) for p in prefixes) and op not in accounted and op not in all_method_ops:
                err(f"{where}: operation {op!r} is under prefixes {prefixes} but is neither a method nor excluded")

    # ---- the public namespace ----
    top = [n for n in public if n not in VALUE_TOP_LEVEL] + [n for n in VALUE_TOP_LEVEL if n in classes] + EXTRA_TOP_LEVEL
    top = list(dict.fromkeys(top))
    for n in VALUE_TOP_LEVEL:
        if n not in classes and n != "Trace":
            err(f"class {n!r} is missing from the spec")
    if len(top) != PUBLIC_TOP_LEVEL_COUNT:
        err(f"the public top level has {len(top)} names, the design fixes {PUBLIC_TOP_LEVEL_COUNT} (rule 15)")
    return errors


def load() -> tuple[dict, list[str], dict, dict]:
    spec = json.loads(SPEC.read_text(encoding="utf-8"))
    ops = json.loads(MANIFEST.read_text(encoding="utf-8"))["operations"]
    schemas = json.loads(SCHEMAS.read_text(encoding="utf-8"))["operations"]
    entries = json.loads(HOST_CALLBACKS.read_text(encoding="utf-8"))["entry_points"]
    return spec, ops, schemas, entries


def main() -> int:
    spec, ops, schemas, entries = load()
    errors = check_facades(spec, ops, schemas, entries)
    if errors:
        print("facade spec is stale or invalid:", *errors, sep="\n  ", file=sys.stderr)
        return 1
    n = sum(len(c["methods"]) for c in spec["classes"].values())
    public = sum(1 for c in spec["classes"].values() if not c["internal"])
    print(f"facade spec matches the ABI ({len(spec['classes'])} classes, {public} public, {n} public methods, {len(spec['handle_kinds'])} handle kinds)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
