#!/usr/bin/env python3
"""Check the Rust-owned host-callback spec (crates/ish-core/schemas/host-callbacks.json).

ish.h documents the callback conventions only in comments. The spec states them in a form SDK generators
can consume: the convention of every callback kind, the request/response schemas of the entry points that
take callbacks (workflow graph run, durable callback step, storage connector), and the payload schemas of
the storage callback. This gate keeps it from going stale:

* the callback kinds are exactly the callback typedefs of ish.h (minus the `*_free` ones), each naming its typedef;
* every entry point is a real ish.h entry point that accepts the callback kind it declares;
* every entry-point family lists real entry points, names a catalog operation whose request declares the
  dispatch fields, and reserves only callback names and texts that the Rust core and ish.h define;
* every schema is self-contained, uses only keywords the Rust catalog validator supports, and has no dangling `$ref`;
* the workflow graph definitions are identical to the ones `workflow.graph.validate` publishes;
* the storage callback dispatch table has one entry per `op` branch of the storage request schema, and a response
  schema per op; the workflow adapter methods are listed.
"""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
SPEC = ROOT / "crates/ish-core/schemas/host-callbacks.json"
HEADER = ROOT / "sdks/c/include/ish.h"
SCHEMAS = ROOT / "crates/ish-core/schemas/operation-schemas.json"

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_abi_manifest  # noqa: E402


def header_facts(text: str) -> tuple[dict[str, str], dict[str, list[str]]]:
    """({callback kind: typedef}, {entry point: [callback typedefs it takes]}) from ish.h."""
    text = re.sub(r"/\*.*?\*/", "", text, flags=re.S)
    typedefs = {}
    for match in re.finditer(r"typedef\s+\w+\s*\(\*(\w+)\)\s*\(", text):
        name = match.group(1)
        if "free" not in name:
            typedefs[re.sub(r"^ish_|_callback$", "", name)] = name
    all_typedefs = set(re.findall(r"typedef\s+\w+\s*\(\*(\w+)\)\s*\(", text))
    entries = {}
    stripped = re.sub(r"typedef[^;]*;", "", text, flags=re.S)
    for match in re.finditer(r"\b(ish_ffi_\w+)\s*\((.*?)\)\s*;", stripped, flags=re.S):
        entries[match.group(1)] = [t for t in re.findall(r"\b(ish_\w+_callback)\b", match.group(2)) if t in all_typedefs]
    return typedefs, entries


def host_ops_source() -> str:
    return (ROOT / "crates/ish-core/src/ffi/host_ops.rs").read_text(encoding="utf-8")


def wal_source() -> str:
    return (ROOT / "crates/ish-storage/src/wal.rs").read_text(encoding="utf-8")


def rust_source() -> str:
    """The Rust files that own the agent tool-callback dispatch texts."""
    return "".join(
        (ROOT / path).read_text(encoding="utf-8")
        for path in (
            "crates/ish-core/src/ffi.rs",
            "crates/ish-core/src/ffi/c_api.rs",
            "crates/ish-core/src/ffi/host_ops.rs",
            "crates/ish-core/src/ffi/host_sandbox.rs",
            "crates/ish-core/src/ffi/server_host.rs",
            "crates/ish-core/src/ffi/async_fleet.rs",
            "crates/ish-core/src/ffi/completion.rs",
            "crates/ish-engine/src/subagents.rs",
        )
    )


def check(spec: dict, header: str, catalog: dict) -> list[str]:
    errors: list[str] = []

    def err(message: str) -> None:
        errors.append(message)

    if spec.get("host_callbacks_spec_version") != 1:
        err("host_callbacks_spec_version must be 1")
    kinds, entries = header_facts(header)
    declared = spec.get("callback_kinds", {})
    if set(declared) != set(kinds):
        err(f"callback_kinds {sorted(declared)} must equal the ish.h callback kinds {sorted(kinds)}")
    for kind, entry in declared.items():
        if kind in kinds and entry.get("typedef") != kinds[kind]:
            err(f"callback kind {kind}: typedef must be {kinds[kind]}")
        if not isinstance(entry.get("convention"), str) or not entry["convention"]:
            err(f"callback kind {kind}: a convention text is required")

    def check_schema(schema: object, where: str) -> None:
        if not isinstance(schema, dict):
            err(f"{where}: schema must be an object")
            return
        try:
            check_abi_manifest.check_schema_keywords(schema, where)
        except ValueError as error:
            err(str(error))

    def check_entry_dispatch(name: str, entry: dict) -> None:
        """Reserved callback names and the registered_handlers field of an entry point's dispatch."""
        dispatch = entry.get("dispatch", {})
        registered = dispatch.get("registered_field")
        if registered is not None:
            if registered not in entry.get("request_schema", {}).get("properties", {}) and name != "ish_ffi_call_with_handlers":
                err(f"entry point {name}: dispatch.registered_field {registered!r} is not a request property")
            if registered not in header:
                err(f"entry point {name}: ish.h must document {registered}")
            text = dispatch.get("missing_handler_error", "")
            if not text or text.split("<")[0] not in rust_source():
                err(f"entry point {name}: dispatch.missing_handler_error is not a text of the Rust core")
        for reserved, row in dispatch.get("reserved_names", {}).items():
            if not reserved.startswith("__ish_"):
                err(f"entry point {name}: reserved callback name {reserved!r} must begin with __ish_")
            if f'"{reserved}"' not in rust_source():
                err(f"entry point {name}: reserved callback name {reserved!r} is not defined by the Rust core")
            if reserved not in header:
                err(f"entry point {name}: ish.h must document the reserved callback name {reserved}")
            check_schema(row.get("arguments"), f"{name}.dispatch.reserved_names.{reserved}.arguments")
            unregistered = row.get("omitted_when_unregistered")
            if unregistered is not None:
                quoted = re.findall(r"'([^']+)'", unregistered)
                if not quoted or not all(text in rust_source() or text in wal_source() for text in quoted):
                    err(f"entry point {name}: {reserved}.omitted_when_unregistered must quote a text of the Rust core")

    def check_entry_operations(name: str, entry: dict) -> None:
        """`operations`: entry points that run several catalog operations over one callback."""
        operations = entry.get("operations")
        if operations is None:
            return
        arms = set(re.findall(r'^\s*"([a-z0-9_]+\.[a-z0-9_.]+)"\s*=>', host_ops_source(), re.M))
        if set(operations) != arms:
            err(f"entry point {name}: operations {sorted(operations)} must equal the host_ops.rs operations {sorted(arms)}")
        listed = entry.get("request_schema", {}).get("properties", {}).get("operation", {}).get("enum", [])
        if sorted(listed) != sorted(operations):
            err(f"entry point {name}: the request `operation` enum must list exactly the operations")
        for op, row in operations.items():
            where = f"entry point {name} operation {op}"
            if row.get("request_operation") not in catalog["operations"]:
                err(f"{where}: request_operation {row.get('request_operation')!r} is not a catalog operation")
                continue
            if op not in catalog["operations"]:
                err(f"{where}: is not a catalog operation")
            properties = catalog["operations"][row["request_operation"]]["request_schema"].get("properties", {})
            dispatch = row.get("dispatch", {})
            if dispatch.get("by") == "kept":  # the handler a Rust handle keeps (no per-call registration)
                if dispatch.get("kept_by") not in spec.get("entry_points", {}):
                    err(f"{where}: dispatch.kept_by {dispatch.get('kept_by')!r} is not an entry point of this spec")
                if dispatch.get("handle_field") not in properties:
                    err(f"{where}: dispatch.handle_field {dispatch.get('handle_field')!r} is not a request property")
            elif dispatch.get("registered_field") not in properties:
                err(f"{where}: dispatch.registered_field {dispatch.get('registered_field')!r} is not a request property")
            text = dispatch.get("missing_handler_error", "")
            if not text or text.split("<")[0] not in rust_source():
                err(f"{where}: dispatch.missing_handler_error is not a text of the Rust core")
            for reserved, reserved_row in dispatch.get("reserved_names", {}).items():
                if not reserved.startswith("__ish_"):
                    err(f"{where}: reserved handler name {reserved!r} must begin with __ish_")
                if f'"{reserved}"' not in rust_source() and f'"{reserved}"' not in header:
                    err(f"{where}: reserved handler name {reserved!r} is not defined by the Rust core")
                if reserved not in header:
                    err(f"{where}: ish.h must document the reserved handler name {reserved}")
                check_schema(reserved_row.get("arguments"), f"{where}.reserved_names.{reserved}.arguments")
            check_schema(row.get("handler_args_schema"), f"{where}.handler_args_schema")
            if not row.get("handler_result"):
                err(f"{where}: handler_result must describe what the handler returns")

    for name, entry in spec.get("entry_points", {}).items():
        if name not in entries:
            err(f"entry point {name} does not exist in ish.h")
            continue
        callback = entry.get("callback")
        if callback not in kinds:
            err(f"entry point {name}: unknown callback kind {callback!r}")
        elif kinds[callback] not in entries[name]:
            err(f"entry point {name} does not take a {kinds[callback]} callback")
        for contract in ("request_schema", "response_schema"):
            check_schema(entry.get(contract), f"{name}.{contract}")
        outlive = entry.get("callbacks_outlive_call")
        if outlive is not None and outlive.get("until") not in kinds:
            err(f"entry point {name}: callbacks_outlive_call.until must be a callback kind")
        if entry.get("request_schema", {}).get("type") != "object":
            err(f"entry point {name}: request_schema must describe a JSON object")
        check_entry_dispatch(name, entry)
        form = entry.get("completion_form")
        if form is not None:  # the completion-mode twin: same request/response, a completion callback
            twin, notice = form.get("entry_point"), form.get("closed_notice")
            if twin not in entries or kinds.get(form.get("callback")) not in entries.get(twin, []):
                err(f"entry point {name}: completion_form must name an ish.h entry point taking its callback kind")
            if notice is not None and (f'"{notice}"' not in rust_source() or notice not in header):
                err(f"entry point {name}: completion_form.closed_notice must be defined by the Rust core and documented in ish.h")

    for name, entry in spec.get("entry_points", {}).items():
        check_entry_operations(name, entry)

    graph = spec.get("entry_points", {}).get("ish_ffi_workflow_graph_run", {})
    run_schema = graph.get("request_schema", {})
    if "graph_handle" not in run_schema.get("properties", {}) or "graph" in run_schema.get("properties", {}):
        err("ish_ffi_workflow_graph_run runs a graph by handle: its request takes graph_handle and no graph member")
    if "graph" in catalog["operations"]["workflow.graph.validate"]["request_schema"].get("properties", {}):
        err("workflow.graph.validate validates a graph by handle: its request takes no graph member")
    dispatch = graph.get("dispatch", {})
    registered = dispatch.get("registered_field")
    if registered not in graph.get("request_schema", {}).get("properties", {}):
        err(f"graph run dispatch.registered_field {registered!r} is not a request property")
    if not dispatch.get("missing_handler_error"):
        err("graph run dispatch must state the missing_handler_error")

    # Entry-point families share one dispatch contract and the schemas of a catalog operation.
    for family_name, family in spec.get("entry_point_families", {}).items():
        where = f"entry point family {family_name}"
        callback = family.get("callback")
        if callback not in kinds:
            err(f"{where}: unknown callback kind {callback!r}")
            continue
        listed = family.get("entry_points", [])
        for name in listed:
            if name not in entries:
                err(f"{where}: entry point {name} does not exist in ish.h")
            elif kinds[callback] not in entries[name]:
                err(f"{where}: entry point {name} does not take a {kinds[callback]} callback")
        if family_name == "agent_run":
            expected = sorted(
                name for name, taken in entries.items() if name.startswith("ish_ffi_agent_") and kinds[callback] in taken
            )
            if sorted(listed) != expected:
                err(f"{where}: entry_points must be every ish.h agent entry point that takes a {kinds[callback]}: {expected}")
        operation = catalog["operations"].get(family.get("request_operation"))
        if operation is None:
            err(f"{where}: request_operation {family.get('request_operation')!r} is not a catalog operation")
            continue
        properties = operation["request_schema"].get("properties", {})
        dispatch = family.get("dispatch", {})
        if dispatch.get("registered_field") not in properties:
            err(f"{where}: dispatch.registered_field {dispatch.get('registered_field')!r} is not a request property")
        if not dispatch.get("missing_handler_error"):
            err(f"{where}: dispatch must state the missing_handler_error")
        elif dispatch["missing_handler_error"].split("<")[0] not in rust_source():
            err(f"{where}: missing_handler_error is not a text of the Rust core")
        for reserved, row in dispatch.get("reserved_names", {}).items():
            if not reserved.startswith("__ish_"):
                err(f"{where}: reserved callback name {reserved!r} must begin with __ish_")
            if f'"{reserved}"' not in rust_source():
                err(f"{where}: reserved callback name {reserved!r} is not defined by the Rust core")
            if row.get("declared_in") not in properties:
                err(f"{where}: {reserved}.declared_in {row.get('declared_in')!r} is not a request property")
            arguments = spec.get("callbacks", {}).get(row.get("arguments"), {}).get("request_schema")
            if not isinstance(arguments, dict):
                err(f"{where}: {reserved}.arguments must name a callbacks entry with a request_schema")
                continue
            check_schema(arguments, f"callbacks.{row.get('arguments')}.request_schema")
            if row.get("selected_by") not in arguments.get("properties", {}):
                err(f"{where}: {reserved}.selected_by is not a property of its arguments schema")
            if row.get("unknown_error", "").split("<")[0] not in rust_source():
                err(f"{where}: {reserved}.unknown_error is not a text of the Rust core")
            if reserved not in header:
                err(f"{where}: ish.h must document the reserved callback name {reserved}")
        if dispatch.get("registered_field") and dispatch["registered_field"] not in header:
            err(f"{where}: ish.h must document {dispatch['registered_field']}")

    storage = spec.get("callbacks", {}).get("storage", {})
    request = storage.get("request_schema", {})
    check_schema(request, "callbacks.storage.request_schema")
    defs = request.get("$defs", {})
    ops = {}
    for branch in request.get("oneOf", []):
        target = defs.get(branch.get("$ref", "").removeprefix("#/$defs/"), {})
        op = target.get("properties", {}).get("op", {}).get("const")
        if not op:
            err(f"storage request branch {branch} has no op const")
        elif op in ops:
            err(f"storage request op {op!r} appears twice")
        else:
            ops[op] = target
    table = storage.get("dispatch", {})
    if set(table) | {"workflow_adapter"} != set(ops):
        err(f"storage dispatch ops {sorted(table)} must be the request ops {sorted(ops)} minus workflow_adapter")
    if set(storage.get("response", {}).get("by_op", {})) != set(ops):
        err("storage response.by_op must have one schema per request op")
    for op, row in table.items():
        properties = ops.get(op, {}).get("properties", {})
        for argument in row.get("args", []):
            if argument not in properties:
                err(f"storage dispatch {op}: argument {argument!r} is not a request property")
        if row.get("result") not in {"record_or_null", "record_or_nil", "ack", "bool", "records"}:
            err(f"storage dispatch {op}: unknown result kind {row.get('result')!r}")
        if not re.fullmatch(r"[A-Z][A-Za-z0-9]*", row.get("method", "")):
            err(f"storage dispatch {op}: method must be a PascalCase name")
    adapter = ops.get("workflow_adapter", {}).get("properties", {}).get("method", {}).get("enum", [])
    if set(storage.get("workflow_adapter_methods", {})) != set(adapter):
        err("storage workflow_adapter_methods must list every method of the workflow_adapter request")
    open_request = spec.get("entry_points", {}).get("ish_ffi_persistence_open_connector", {}).get("request_schema", {})
    if "scan_mode" not in open_request.get("properties", {}):
        err("ish_ffi_persistence_open_connector must publish scan_mode")
    if "scan" not in table or table["scan"].get("optional"):
        err("the scan op is required of every connector")
    return errors


def load() -> tuple[dict, str, dict]:
    return (
        json.loads(SPEC.read_text(encoding="utf-8")),
        HEADER.read_text(encoding="utf-8"),
        json.loads(SCHEMAS.read_text(encoding="utf-8")),
    )


def main() -> int:
    problems = check(*load())
    if problems:
        print("crates/ish-core/schemas/host-callbacks.json is stale or invalid:", *problems, sep="\n  ", file=sys.stderr)
        return 1
    print("host-callback spec matches ish.h and the operation schemas")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
