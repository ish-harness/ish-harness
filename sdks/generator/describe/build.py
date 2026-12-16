#!/usr/bin/env python3
"""Build the one language-neutral SDK description (sdks/generator/describe/api.json).

Inputs (all Rust-owned or authored once, never per language):
  sdks/c/abi/operations.json                      operation names, ABI version
  crates/ish-core/schemas/operation-schemas.json  request/response schemas
  crates/ish-core/schemas/error-codes.json        the error catalogue
  crates/ish-core/schemas/host-callbacks.json     callback kinds, entry points, notices
  sdks/c/abi/facades.json                         handle kinds and facade classes
  crates/ish-core/schemas/value-types.json         host value types (named like the schemas: by title)
  sdks/conformance/operation_exposure.json         rust_internal operations (no public method)
  sdks/generator/describe/runtime.json            the authored runtime description
  sdks/generator/targets/native_library.py        the native-library lookup (runtime.library)

Every emitter reads api.json and nothing else. `--check` fails when the committed file differs.
"""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
sys.path.insert(0, str(HERE))
from typemodel import JSON, TypeModel, pascal, snake, type_of  # noqa: E402

sys.path.insert(0, str(HERE.parent))
from targets import native_library  # noqa: E402  (by package: the target modules csharp, go, java... never share a module name with the emitters)

OUT = HERE / "api.json"


def load(path: str):
    return json.loads((ROOT / path).read_text(encoding="utf-8"))


def fn_short(fn: str) -> str:
    return fn.removeprefix("ish_ffi_")


def guard_of(types: dict, variant: dict) -> dict:
    """{member key: the values it may hold} for the required members of a union variant that hold a constant or an enum value."""
    consts = {f["key"]: [f["const"]] for f in variant["fields"] if f["required"] and "const" in f}
    if consts:
        return consts
    return {f["key"]: [v["value"] for v in types[f["type"]["name"]]["values"]]
            for f in variant["fields"] if f["required"] and f["type"]["k"] == "type" and types[f["type"]["name"]]["kind"] == "enum"}


def workspace_version() -> str:
    return re.search(r'(?m)^version\s*=\s*"([^"]+)"', (ROOT / "Cargo.toml").read_text(encoding="utf-8")).group(1)


def build() -> dict:
    manifest = load("sdks/c/abi/operations.json")
    schemas = load("crates/ish-core/schemas/operation-schemas.json")["operations"]
    host = load("crates/ish-core/schemas/host-callbacks.json")
    errors = load("crates/ish-core/schemas/error-codes.json")
    facades = load("sdks/c/abi/facades.json")
    value_types = load("crates/ish-core/schemas/value-types.json")
    exposure = load("sdks/conformance/operation_exposure.json")
    runtime = json.loads((HERE / "runtime.json").read_text(encoding="utf-8"))
    runtime["library"] = native_library.describe()  # the one lookup, defined once in targets/native_library.py
    ops = manifest["operations"]
    internal = set(exposure["rust_internal"])

    M = TypeModel()
    op_types: dict[str, dict] = {}
    for op in ops:
        sch = schemas[op]
        req = M.root(pascal(op) + "Request", sch["request_schema"], "request")
        res = M.root(pascal(op) + "Response", sch["response_schema"], "response")
        op_types[op] = {"request": req["name"] if req else None, "response": res["name"] if res else None,
                        "doc": sch["request_schema"].get("description", "") or sch.get("title", "")}
    entry_types: dict[str, dict] = {}
    for fn, entry in sorted(host["entry_points"].items()):
        base = pascal(fn_short(fn))
        req = M.root(base + "Request", entry["request_schema"], "request")
        res = M.root(base + "Response", entry["response_schema"], "response")
        entry_types[fn] = {"request": req["name"] if req else None, "response": res["name"] if res else None}
    # storage connector request: a union of the Storage* definitions
    storage = host["callbacks"]["storage"]["request_schema"]
    M.defs = storage.get("$defs", {})
    M.direction = "response"
    variants = [M.def_ref(v["$ref"])["name"] for v in storage["oneOf"]]
    M.types["StorageRequest"] = {"kind": "union", "name": "StorageRequest", "doc": storage.get("description", ""), "variants": variants}
    M.names.add("StorageRequest")
    for t in list(M.types.values()):
        if t["kind"] == "union":
            for v in t["variants"]:
                M.types[v]["union_member"] = True
            # What tells the variants apart, so every SDK decodes a value into the variant Rust meant: a required member holding a
            # constant (`op: "get"`) or a member of a closed value set (an enum). Variants without one are told apart by their members.
            t["guards"] = {v: guard_of(M.types, M.types[v]) for v in t["variants"]}
    for cb, name in (("host_subagent", "HostSubagentRequest"), ("fleet_subagent", "FleetSubagentRequest"), ("host_persistence", "HostPersistenceRequest")):
        M.root(name, host["callbacks"][cb]["request_schema"], "response")
    for vname, vschema in value_types["structs"].items():
        M.root(vname, vschema, "response")

    if M.positional:
        raise SystemExit("type names the generator would derive from a position; name each with `title` (an inline object or string "
                         "enum), a `$defs` entry or `x-ish-name` (a payload root) in the Rust schema (crates/ish-core/schemas):\n  "
                         + "\n  ".join(M.positional))

    facade_names = list(facades["facades"])
    lowered: dict[str, set[str]] = {}
    for n in [*M.types, *facade_names]:
        lowered.setdefault(n.lower(), set()).add(n)
    clash = {k: sorted(v) for k, v in lowered.items() if len(v) > 1}
    if clash:
        raise SystemExit(f"type names that differ only in letter case (their files collide on case-insensitive file systems): {clash}")

    # A struct is "all-optional" (every member optional, Default) only when Rust never sends it: a type a response or a host callback
    # request carries has its members required as the Rust schema declares (what Rust always sends is never unwrapped by an SDK).
    def reach(names: set[str]) -> set[str]:
        seen: set[str] = set()
        stack = list(names)
        while stack:
            n = stack.pop()
            if n in seen or n not in M.types:
                continue
            seen.add(n)
            t = M.types[n]
            if t["kind"] == "union":
                stack += t["variants"]
            elif t["kind"] == "struct":
                for f in t["fields"]:
                    ty = f["type"]
                    while ty["k"] in ("list", "map"):
                        ty = ty["of"]
                    if ty["k"] == "type":
                        stack.append(ty["name"])
        return seen

    response_roots = {t["response"] for t in op_types.values() if t["response"]} | {t["response"] for t in entry_types.values() if t["response"]}
    rust_sent = reach(response_roots | {"HostModelRequest", "HostSubagentRequest", "FleetSubagentRequest", "HostPersistenceRequest", "LifecycleRequest", "StorageRequest"})
    for n, t in M.types.items():
        if t["kind"] == "struct":
            t["all_optional"] = n not in rust_sent

    M.types["AbiVersion"] = {"kind": "struct", "name": "AbiVersion", "doc": "The ABI version of the native core.", "open": False, "root": None,
                             "string_shorthand": None, "all_optional": False, "direction": "response",
                             "fields": [{"key": "major", "name": "major", "type": {"k": "integer"}, "required": True, "nullable": False, "doc": ""},
                                        {"key": "minor", "name": "minor", "type": {"k": "integer"}, "required": True, "nullable": False, "doc": ""}]}
    entry_only = {"agent.run"} | set(host["entry_points"]["ish_ffi_call_with_handlers"]["operations"])
    client_methods = []
    for op in ops:
        if op in internal or op in entry_only:
            continue
        t = op_types[op]
        client_methods.append({"name": op.replace(".", "_"), "op": op, "request": t["request"], "response": t["response"], "doc": t["doc"],
                               "cancellable": bool(schemas[op].get("cancellable", False))})

    def field_type(struct: str | None, field: str):
        if struct is None:
            return None
        for f in M.types[struct]["fields"]:
            if f["key"] == field:
                return f
        raise SystemExit(f"{struct} has no member {field!r}")

    def result_of(op: str, result):
        resp = op_types[op]["response"]
        if result is None:
            return {"kind": "ack"}
        if result == "*":
            return {"kind": "whole", "type": type_of(resp) if resp else JSON}
        f = field_type(resp, result)
        return {"kind": "field", "field": result, "name": f["name"], "type": f["type"], "nullable": f["nullable"] or not f["required"]}

    kinds = facades["handle_kinds"]
    handle_kinds = {}
    for k, v in kinds.items():
        c = op_types[v["creator"]]
        handle_kinds[k] = {**v, "creator_request": c["request"], "creator_response": c["response"]}

    facade_out = {}
    seen_alias = []
    for cls, f in facades["facades"].items():
        kind = f["handle_kind"]
        uses = f.get("uses_handle")
        hk = kinds[kind] if kind else (kinds[uses["kind"]] if uses else None)
        owner_kind = kind or (uses["kind"] if uses else None)
        creator = None
        if hk and (kind or uses.get("create")):
            c = op_types[hk["creator"]]
            creator = {"op": hk["creator"], "request": c["request"], "response": c["response"]}
        methods, signatures = [], {}
        for m in f["methods"]:
            sig = (m["op"], json.dumps(m.get("fixed", {}), sort_keys=True), m["result"])
            if sig in signatures:
                seen_alias.append(f"{cls}.{m['name']} duplicates {cls}.{signatures[sig]}")
            signatures[sig] = m["name"]
            t = op_types[m["op"]]
            methods.append({"name": m["name"], "op": m["op"], "request": t["request"], "response": t["response"],
                            "result": result_of(m["op"], m["result"]), "fixed": m.get("fixed", {}), "handlers": m.get("handlers", []),
                            "doc": t["doc"], "cancellable": bool(schemas[m["op"]].get("cancellable", False))})
        carriers = [t["request"] for t in (op_types[m["op"]] for m in f["methods"])]
        ctor_fields = []
        for name in f.get("constructor_fields", []):
            for r in carriers + [entry_types[c["entry"]]["request"] for c in f.get("callback_methods", [])] + (
                    [entry_types[f["graph"]["run"]]["request"]] if f.get("graph") else []):
                if r and any(x["key"] == name for x in M.types[r]["fields"]):
                    ft = field_type(r, name)
                    ctor_fields.append({"key": name, "name": ft["name"], "type": ft["type"]})
                    break
        defaults = []
        for name in f.get("request_defaults", []):
            for r in carriers:
                if r and any(x["key"] == name for x in M.types[r]["fields"]):
                    ft = field_type(r, name)
                    defaults.append({"key": name, "name": ft["name"], "type": ft["type"]})
                    break
        props = []
        for prop, field in f.get("constructor_response_properties", {}).items():
            ft = field_type(creator["response"], field)
            props.append({"name": snake(prop), "field": field, "type": ft["type"], "optional": True})  # owner decision 0.1.7: every member is optional to read (absent for an attached or borrowed handle); Rust refuses what it needs
        callbacks = []
        for c in f.get("callback_methods", []):
            e = entry_types[c["entry"]]
            callbacks.append({"name": c["name"], "entry": c["entry"], "request": e["request"], "response": e["response"],
                              "result": ({"kind": "whole", "type": type_of(e["response"])} if c["result"] == "*" else
                                         {"kind": "field", **{k: v for k, v in zip(("field", "name", "type", "nullable"), (c["result"], *(lambda ft: (ft["name"], ft["type"], ft["nullable"] or not ft["required"]))(field_type(e["response"], c["result"]))))}}),
                              "reserved": c.get("reserved", [])})
        dyn = [{"name": m["name"], "entry": m["entry"], "op": m["op"], "request": op_types[m["op"]]["request"],
                "response": op_types[m["op"]]["response"], "result": result_of(m["op"], m["result"]),
                "cancellable": bool(schemas[m["op"]].get("cancellable", False))} for m in f.get("dynamic_handler_methods", [])]
        graph = None
        if f.get("graph"):
            g = f["graph"]
            graph = {"validate_op": g["validate"], "validate_request": op_types[g["validate"]]["request"],
                     "validate_response": op_types[g["validate"]]["response"], "run_entry": g["run"],
                     "run_request": entry_types[g["run"]]["request"], "run_response": entry_types[g["run"]]["response"]}
        facade_out[cls] = {"name": cls, "handle_kind": kind, "owner_kind": owner_kind, "uses_handle": uses, "handle_field": hk["request_field"] if hk else None,
                           "creator": creator, "constructor_fields": ctor_fields, "request_defaults": defaults, "properties": props,
                           "methods": methods, "callback_methods": callbacks, "dynamic_handler_methods": dyn, "graph": graph,
                           "host_engine": f.get("host_engine"), "excluded": f["excluded"]}
    if seen_alias:
        raise SystemExit("facades.json has aliased methods (no aliases allowed):\n  " + "\n  ".join(seen_alias))

    entry_classes = []
    for c in runtime["entry_classes"]["classes"]:
        spec_entry = c["spec_entry"]
        cls_methods = []
        for op in ops:
            if op.startswith(c["prefix"]) and op not in c["excluded"] and op not in internal:
                t = op_types[op]
                cls_methods.append({"name": op[len(c["prefix"]):].replace(".", "_"), "op": op, "request": t["request"], "response": t["response"],
                                    "result": {"kind": "whole", "type": type_of(t["response"]) if t["response"] else JSON}, "fixed": {}, "handlers": [], "doc": t["doc"]})
        entry_classes.append({**c, "request": entry_types[spec_entry]["request"], "response": entry_types[spec_entry]["response"], "methods": cls_methods})

    entries = {}
    for fn, e in sorted(host["entry_points"].items()):
        entries[fn_short(fn)] = {"c_function": fn, "callback": e["callback"], "request": entry_types[fn]["request"], "response": entry_types[fn]["response"],
                                 "dispatch": e.get("dispatch"), "retained_until": (e.get("callbacks_outlive_call") or {}).get("until"),
                                 "completion_entry": (e.get("completion_form") or {}).get("entry_point"),
                                 "cancellable": bool(e.get("cancellable", False)),
                                 "closed_notice": (e.get("completion_form") or {}).get("closed_notice")}

    classes: dict[str, dict] = {}
    every_code = {**errors["codes"], **errors["host_codes"]}
    if len(every_code) != len(errors["codes"]) + len(errors["host_codes"]):
        raise SystemExit("error-codes.json: a code is in both codes and host_codes")
    for code, t in errors["host_codes"].items():
        placeholders = set(re.findall(r"\{(\w+)\}", t["message"]))
        if placeholders != set(t["required"]):
            raise SystemExit(f"host code {code}: message placeholders {sorted(placeholders)} are not exactly its required details {t['required']}")
    for t in every_code.values():
        c = classes.setdefault(t["type"], {"name": t["type"], "codes": [], "doc": t["description"], "details": {}})
        c["details"].update(t["details"])
        c.setdefault("_required", []).append(set(t.get("required", [])))
        stray = set(t.get("required", [])) - set(t["details"])
        if stray:
            raise SystemExit(f"error {t['type']}: required lists members that are not details members: {sorted(stray)}")
    for c in classes.values():
        per_code = c.pop("_required")
        c["required"] = [m for m in c["details"] if all(m in codes for codes in per_code)]
    for c in classes.values():
        for member, spec in c["details"].items():
            named = spec.get("x-ish-type")
            if named is not None and (named not in M.types or M.types[named]["kind"] != "struct"):
                raise SystemExit(f"error {c['name']} details.{member}: x-ish-type {named!r} is not a struct type of the API")
    for code, t in every_code.items():
        classes[t["type"]]["codes"].append(code)
    error_out = {"base": runtime["errors"]["base"], "classes": classes, "codes": {c: t["type"] for c, t in every_code.items()},
                 "host": {c: {"type": t["type"], "message": t["message"], "required": t["required"]} for c, t in errors["host_codes"].items()},
                 "callback_details": errors["callback_details"]}

    description = {
        "description_version": 1,
        "package_version": workspace_version(),
        "abi": manifest["abi_version"],
        "operation_count": len(ops),
        "types": M.types,
        "operations": {op: {**op_types[op], "internal": op in internal, "entry_only": op in entry_only, "cancellable": bool(schemas[op].get("cancellable", False))} for op in ops},
        "client_methods": client_methods,
        "handle_kinds": handle_kinds,
        "facades": facade_out,
        "entries": entries,
        "entry_classes": entry_classes,
        "connector": {**runtime["entry_classes"]["persistence_connector"], "request": entry_types[runtime["entry_classes"]["persistence_connector"]["spec_entry"]]["request"]},
        "notices": host["notices"],
        "errors": error_out,
        "runtime": runtime,
    }
    return description


def render(description: dict) -> str:
    return json.dumps(description, indent=1, sort_keys=False, ensure_ascii=False) + "\n"


def main(argv: list[str]) -> int:
    text = render(build())
    if "--check" in argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            print("sdks/generator/describe/api.json is stale: run python3 sdks/generator/describe/build.py", file=sys.stderr)
            return 1
        print("api.json is current")
        return 0
    OUT.write_text(text, encoding="utf-8")
    d = json.loads(text)
    print(f"wrote {OUT.relative_to(ROOT)}: {len(d['types'])} types, {len(d['client_methods'])} client methods, {len(d['facades'])} facades, {len(d['errors']['classes'])} error classes")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
