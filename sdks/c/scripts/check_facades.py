#!/usr/bin/env python3
"""Check the language-neutral facade spec (sdks/c/abi/facades.json) against the ABI.

The spec lists the host classes that are pure wrappers over operations (handle kinds, one
operation per method, which response field a method returns). It names only operations, request
and response fields, and snake_case method names, so every SDK generator can consume it. This gate
keeps it from going stale:

* every operation, request field and response field it names exists in the manifest / schemas;
* every operation under a facade's prefixes is either a method, the constructor, the close
  operation, or listed under ``excluded`` with a reason (a new Rust operation forces a decision);
* handle kinds name a real creator (whose response carries ``handle``) and a real close operation;
* the facade-owned handle field exists in every request that receives it;
* ``fixed`` values fit the request field they fill;
* ``constructor_response_properties`` (host property name -> creator response field) name real, scalar creator response fields;
* ``request_defaults`` (request fields the host supplies once at construction) are optional request fields of the
  facade's methods, never the handle field;
* ``uses_handle`` (a handle of a kind another facade owns) names an owned kind, on a facade with no handle kind of its own;
* ``constructor_fields`` are request fields of the facade's methods, callback methods or graph run, never the handle field;
* ``host_engine`` (the handler a facade keeps one engine for) is a handler of one of the facade's methods;
* ``handlers`` (on a method) name the fixed handlers of an ish_ffi_call_with_handlers operation (host-callbacks.json);
* ``callback_methods`` name host-callback entry points (host-callbacks.json) and a real response field; their
  ``reserved`` names are reserved callback names of the entry, whose dispatch names a registered field and a request field;
* ``graph`` names a run entry point whose request carries ``graph``, a validate operation taking ``graph``, and a
  ``pending_approval`` status/member the run response really has.
"""

from __future__ import annotations

import json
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
HANDLE_KIND_KEYS = {"creator", "close", "owned_prefix", "request_field"}
FACADE_KEYS = {"handle_kind", "prefixes", "methods", "excluded", "constructor_handle_fields", "constructor_response_properties",
               "request_defaults", "uses_handle", "constructor_fields", "callback_methods", "graph", "host_engine",
               "dynamic_handler_methods"}
USES_HANDLE_KEYS = {"kind", "create"}
CALLBACK_METHOD_KEYS = {"name", "entry", "result"}
CALLBACK_METHOD_OPTIONAL_KEYS = {"reserved"}
GRAPH_KEYS = {"run", "validate", "pending_approval"}
METHOD_KEYS = {"name", "op", "result", "fixed", "handlers"}


def props(schema: dict) -> dict:
    return schema.get("properties", {}) if isinstance(schema, dict) else {}


def check_facades(spec: dict, operations: list[str], schemas: dict, entries: dict | None = None) -> list[str]:
    errors: list[str] = []
    entries = entries or {}
    ops = set(operations)

    def err(msg: str) -> None:
        errors.append(msg)

    def req(op: str) -> dict:
        return schemas.get(op, {}).get("request_schema", {})

    def res(op: str) -> dict:
        return schemas.get(op, {}).get("response_schema", {})

    if spec.get("facade_spec_version") != 1:
        err("facade_spec_version must be 1")
    kinds = spec.get("handle_kinds", {})
    for kind, k in sorted(kinds.items()):
        if set(k) != HANDLE_KIND_KEYS:
            err(f"handle kind {kind}: keys must be {sorted(HANDLE_KIND_KEYS)}")
            continue
        for key in ("creator", "close"):
            if k[key] not in ops:
                err(f"handle kind {kind}: {key} operation {k[key]!r} does not exist")
        if k["creator"] in ops and "handle" not in props(res(k["creator"])):
            err(f"handle kind {kind}: creator {k['creator']} response has no 'handle' field")
        if k["close"] in ops:
            close_req = req(k["close"])
            if k["request_field"] not in props(close_req) or k["request_field"] not in close_req.get("required", []):
                err(f"handle kind {kind}: close {k['close']} does not require request field {k['request_field']!r}")
        if not any(o.startswith(k["owned_prefix"]) for o in ops):
            err(f"handle kind {kind}: owned_prefix {k['owned_prefix']!r} matches no operation")
        if not k["creator"].startswith(k["owned_prefix"]):
            err(f"handle kind {kind}: creator {k['creator']} is outside owned_prefix {k['owned_prefix']!r}")

    facades = spec.get("facades", {})
    by_kind: dict[str, list[str]] = {}
    for cls, f in facades.items():
        if f.get("handle_kind"):
            by_kind.setdefault(f["handle_kind"], []).append(cls)
    for kind, owners in sorted(by_kind.items()):
        if len(owners) > 1:
            err(f"handle kind {kind} is owned by several facades: {owners}")

    for cls, f in sorted(facades.items()):
        where = f"facade {cls}"
        if not CLASS.match(cls):
            err(f"{where}: class name must be PascalCase")
        missing = {"handle_kind", "prefixes", "methods", "excluded"} - set(f)
        unknown = set(f) - FACADE_KEYS
        if missing or unknown:
            err(f"{where}: missing keys {sorted(missing)}, unknown keys {sorted(unknown)}")
            continue
        engine = f.get("host_engine")
        if engine is not None and not any(engine in m.get("handlers", []) for m in f["methods"]):
            err(f"{where}: host_engine {engine!r} is not a handler of any of its methods")
        kind = f["handle_kind"]
        k = kinds.get(kind) if kind else None
        if kind and k is None:
            err(f"{where}: unknown handle kind {kind!r}")
            continue
        prefixes = f["prefixes"]
        if not prefixes:
            err(f"{where}: prefixes must not be empty")
        if k and not any(k["owned_prefix"].startswith(p) for p in prefixes):
            err(f"{where}: prefixes {prefixes} do not cover handle kind {kind}'s owned prefix")
        for field, fkind in f.get("constructor_handle_fields", {}).items():
            if not k:
                err(f"{where}: constructor_handle_fields needs a handle kind")
            elif field not in props(req(k["creator"])):
                err(f"{where}: constructor field {field!r} is not a request field of {k['creator']}")
            if fkind not in kinds:
                err(f"{where}: constructor field {field!r} names unknown handle kind {fkind!r}")
            elif fkind not in by_kind:
                err(f"{where}: constructor field {field!r}: no facade owns handle kind {fkind!r}")
        for prop, field in f.get("constructor_response_properties", {}).items():
            if not k:
                err(f"{where}: constructor_response_properties needs a handle kind")
                continue
            if not SNAKE.match(prop):
                err(f"{where}: constructor response property {prop!r} must be snake_case")
            field_schema = props(res(k["creator"])).get(field)
            if field_schema is None:
                err(f"{where}: constructor response property {prop!r}: {field!r} is not a response field of {k['creator']}")
            elif not set([field_schema.get("type")] if isinstance(field_schema.get("type"), str)
                         else field_schema.get("type") or ["object"]) <= {"string", "integer", "number", "boolean", "null"}:
                err(f"{where}: constructor response property {prop!r}: {field!r} must be a scalar (string, integer, number or "
                    f"boolean, possibly nullable)")
        defaults = f.get("request_defaults", [])
        for field in defaults:
            carriers = [m["op"] for m in f["methods"] if field in props(req(m["op"]))]
            if not carriers:
                err(f"{where}: request default {field!r} is a request field of no method")
            for op in carriers:
                if field in req(op).get("required", []):
                    err(f"{where}: request default {field!r} is required by {op}; defaults fill optional fields only")
                if k and field == k["request_field"]:
                    err(f"{where}: the handle field cannot be a request default")
        uses = f.get("uses_handle")
        hk = None  # the handle kind whose request field the facade fills (its own or a borrowed one)
        if uses is not None:
            if not isinstance(uses, dict) or set(uses) != USES_HANDLE_KEYS or not isinstance(uses.get("create"), bool):
                err(f"{where}: uses_handle keys must be {sorted(USES_HANDLE_KEYS)} with a boolean 'create'")
            elif kind:
                err(f"{where}: uses_handle is for facades with no handle kind of their own")
            elif uses["kind"] not in kinds:
                err(f"{where}: uses_handle names unknown handle kind {uses['kind']!r}")
            elif uses["kind"] not in by_kind:
                err(f"{where}: uses_handle kind {uses['kind']!r} is owned by no facade")
            else:
                hk = kinds[uses["kind"]]
        hk = hk or k

        def entry_req(name: str) -> dict:
            return entries.get(name, {}).get("request_schema", {})

        graph = f.get("graph")
        callbacks = f.get("callback_methods", [])
        field_carriers = [props(req(m["op"])) for m in f["methods"] if isinstance(m, dict) and m.get("op") in schemas]
        field_carriers += [props(entry_req(c["entry"])) for c in callbacks if isinstance(c, dict) and c.get("entry") in entries]
        if isinstance(graph, dict) and graph.get("run") in entries:
            field_carriers.append(props(entry_req(graph["run"])))
        for field in f.get("constructor_fields", []):
            if not isinstance(field, str) or not any(field in c for c in field_carriers):
                err(f"{where}: constructor field {field!r} is a request field of no method, callback method or graph run")
            if hk and field == hk["request_field"]:
                err(f"{where}: the handle field cannot be a constructor field")
            if field in f.get("request_defaults", []):
                err(f"{where}: {field!r} is both a constructor field and a request default")
        names: set[str] = set()
        for c in callbacks:
            label = f"{where}.{c.get('name') if isinstance(c, dict) else c}"
            if not isinstance(c, dict) or not CALLBACK_METHOD_KEYS <= set(c) <= CALLBACK_METHOD_KEYS | CALLBACK_METHOD_OPTIONAL_KEYS:
                err(f"{label}: callback method keys must be {sorted(CALLBACK_METHOD_KEYS)} (optionally "
                    f"{sorted(CALLBACK_METHOD_OPTIONAL_KEYS)})")
                continue
            if not SNAKE.match(c["name"]):
                err(f"{label}: method name must be snake_case")
            if c["name"] in names:
                err(f"{label}: duplicate method name")
            names.add(c["name"])
            entry = entries.get(c["entry"])
            if entry is None:
                err(f"{label}: entry point {c['entry']!r} is not in host-callbacks.json")
                continue
            if "reserved" in c:
                dispatch = entry.get("dispatch") or {}
                names = set(dispatch.get("reserved_names", {}))
                if not c["reserved"] or not set(c["reserved"]) <= names or len(set(c["reserved"])) != len(c["reserved"]):
                    err(f"{label}: reserved {c['reserved']} must be distinct reserved names of {c['entry']} {sorted(names)}")
                if not dispatch.get("registered_field") or dispatch.get("by") not in props(entry_req(c["entry"])):
                    err(f"{label}: reserved names need an entry whose dispatch names a registered field and a request field")
            if c["result"] != "*" and c["result"] not in props(entry.get("response_schema", {})):
                err(f"{label}: result field {c['result']!r} is not a property of the {c['entry']} response schema")
            if hk and hk["request_field"] not in props(entry_req(c["entry"])):
                err(f"{label}: {c['entry']} takes no {hk['request_field']!r} for the facade's handle")
        graph_ops: set[str] = set()
        if graph is not None:
            if not isinstance(graph, dict) or not {"run", "validate"} <= set(graph) or set(graph) - GRAPH_KEYS:
                err(f"{where}: graph keys must include run and validate, within {sorted(GRAPH_KEYS)}")
            else:
                run = entries.get(graph["run"])
                if run is None or "graph" not in props(entry_req(graph["run"])):
                    err(f"{where}: graph run {graph['run']!r} is not an entry point taking 'graph'")
                if graph["validate"] not in ops or "graph" not in props(req(graph["validate"])):
                    err(f"{where}: graph validate {graph['validate']!r} is not an operation taking 'graph'")
                graph_ops.add(graph["validate"])
                pending = graph.get("pending_approval")
                if pending is not None and run is not None:
                    rprops = props(run.get("response_schema", {}))
                    if not isinstance(pending, dict) or set(pending) != {"status", "field"}:
                        err(f"{where}: graph pending_approval keys must be ['field', 'status']")
                    elif pending["field"] not in rprops:
                        err(f"{where}: graph pending_approval field {pending['field']!r} is not a {graph['run']} response field")
                    elif pending["status"] not in rprops.get("status", {}).get("enum", []):
                        err(f"{where}: graph pending_approval status {pending['status']!r} is not a {graph['run']} response status")
                    else:
                        approval = rprops[pending["field"]]
                        approval = approval.get("anyOf", [approval])
                        if not any({"reason", "snapshot_id", "action"} <= set(props(a)) for a in approval if isinstance(a, dict)):
                            err(f"{where}: graph pending_approval field {pending['field']!r} lacks reason, snapshot_id and action")
        method_ops: set[str] = set()
        for m in f["methods"]:
            label = f"{where}.{m.get('name')}"
            if set(m) - METHOD_KEYS or not {"name", "op", "result"} <= set(m):
                err(f"{label}: keys must be within {sorted(METHOD_KEYS)} and include name, op, result")
                continue
            if not SNAKE.match(m["name"]):
                err(f"{label}: method name must be snake_case")
            if m["name"] in names:
                err(f"{label}: duplicate method name")
            names.add(m["name"])
            op = m["op"]
            if op not in ops:
                err(f"{label}: operation {op!r} does not exist")
                continue
            if op not in schemas:
                err(f"{label}: operation {op!r} has no schema")
                continue
            method_ops.add(op)
            rq = req(op)
            if hk:
                hf = hk["request_field"]
                if hf in props(rq):
                    if k and not op.startswith(k["owned_prefix"]):
                        err(f"{label}: {op} takes {hf!r} but is outside owned prefix {k['owned_prefix']!r}")
                    if props(rq)[hf].get("type") != "string":
                        err(f"{label}: request field {hf!r} is not a string")
                # The close operation may also be a method when it takes more than the handle (stop(timeout_ms)).
                if k and (op == k["creator"] or (op == k["close"] and set(props(rq)) <= {k["request_field"]})):
                    err(f"{label}: {op} is the constructor/close operation, not a method")
            result = m["result"]
            if result is not None and result != "*":
                rsp = res(op)
                if rsp.get("type") != "object" or result not in props(rsp):
                    err(f"{label}: result field {result!r} is not a property of the {op} response schema")
            if "handlers" in m:
                host_ops = entries.get("ish_ffi_call_with_handlers", {}).get("operations", {})
                fixed = host_ops.get(op, {}).get("dispatch", {}).get("fixed_names")
                if fixed is None:
                    err(f"{label}: handlers need an ish_ffi_call_with_handlers operation with fixed handler names; {op} is not one")
                elif not m["handlers"] or not set(m["handlers"]) <= set(fixed) or len(set(m["handlers"])) != len(m["handlers"]):
                    err(f"{label}: handlers {m['handlers']} must be distinct names of {op}'s fixed handlers {fixed}")
                elif not all(SNAKE.match(name) for name in m["handlers"]):
                    err(f"{label}: handler names must be snake_case")
            for field, value in m.get("fixed", {}).items():
                p = props(rq).get(field)
                if p is None:
                    err(f"{label}: fixed field {field!r} is not a request field of {op}")
                    continue
                if k and field == k["request_field"]:
                    err(f"{label}: the handle field cannot be fixed")
                if "enum" in p and value not in p["enum"]:
                    err(f"{label}: fixed {field}={value!r} is not in the schema enum {p['enum']}")
                if not isinstance(value, (str, bool)):
                    err(f"{label}: fixed values must be strings or booleans")
        excluded = f["excluded"]
        for op, why in excluded.items():
            if op not in ops:
                err(f"{where}: excluded operation {op!r} does not exist")
            if op in method_ops:
                err(f"{where}: {op} is both a method and excluded")
            if not isinstance(why, str) or len(why.strip()) < 10:
                err(f"{where}: excluded {op} needs a reason")
        dynamic = f.get("dynamic_handler_methods", [])
        with_handlers = entries.get("ish_ffi_call_with_handlers", {}).get("operations", {})
        for m in dynamic:
            if set(m) != {"name", "entry", "op", "result"} or m["entry"] != "ish_ffi_call_with_handlers":
                err(f"{where}: dynamic handler method {m.get('name')!r} needs name, entry ish_ffi_call_with_handlers, op, result")
            elif m["op"] not in with_handlers or m["op"] not in ops:
                err(f"{where}: dynamic handler method {m['name']} op {m['op']!r} is not an ish_ffi_call_with_handlers operation")
            elif m["result"] != "*" and m["result"] not in props(res(m["op"])):
                err(f"{where}: dynamic handler method {m['name']} result {m['result']!r} is not a response field of {m['op']}")
        accounted = set(method_ops) | set(excluded) | graph_ops | {m["op"] for m in dynamic if isinstance(m, dict)}
        if k:
            accounted |= {k["creator"], k["close"]}
        for op in sorted(ops):
            if any(op.startswith(p) for p in prefixes) and op not in accounted:
                err(f"{where}: operation {op!r} is under prefixes {prefixes} but is neither a method nor excluded")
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
    n = sum(len(f["methods"]) for f in spec["facades"].values())
    print(f"facade spec matches the ABI ({len(spec['facades'])} facades, {n} methods, {len(spec['handle_kinds'])} handle kinds)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
