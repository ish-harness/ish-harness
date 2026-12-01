#!/usr/bin/env python3
"""Generate explicit declaration-to-bridge-to-Rust source records.

The output is a reviewable ledger derived from the public API inventory. It is
evidence of intended ownership and source locations, not a language-aware call
graph proof.
"""

from __future__ import annotations

import importlib.util
import json
from pathlib import Path

PYTHON_AUDIT = Path("/tmp/python-callpath-audit.json")
GO_TS_AUDIT = Path("/tmp/go-ts-callpath-audit.json")

ROOT = Path(__file__).resolve().parents[2]
CHECKER = Path(__file__).with_name("check_source_ownership.py")
OUTPUT = Path(__file__).with_name("source-ownership-map.json")


def main() -> int:
    spec = importlib.util.spec_from_file_location("ownership_checker", CHECKER)
    assert spec and spec.loader
    checker = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(checker)

    inventory = json.loads(checker.INVENTORY.read_text())
    capabilities = json.loads(checker.CAPABILITIES.read_text())
    operations = set(json.loads(checker.MANIFEST.read_text())["operations"])
    feature_ids = {
        feature["id"] for feature in capabilities.get("feature_inventory", [])
    }
    api_items = {item["id"]: item for item in inventory.get("api_items", [])}
    # Keep already reviewed source evidence as the authoritative starting
    # point. The /tmp audit exports are useful for bootstrapping new records,
    # but they can be older than the source and must never silently replace a
    # stronger checked-in record during regeneration. The checker below will
    # reject preserved evidence when its body/signature no longer matches.
    existing_records = {}
    if OUTPUT.is_file():
        existing_records = {
            row.get("id"): row
            for row in json.loads(OUTPUT.read_text()).get("call_paths", [])
            if isinstance(row, dict) and isinstance(row.get("id"), str)
        }
    all_sources = {
        sdk: checker.source_files(ROOT / "sdks" / sdk)
        for sdk in ("python", "typescript", "go", "csharp", "java")
    }
    python_evidence = {}
    if PYTHON_AUDIT.is_file():
        python_evidence = {
            row["id"]: row.get("evidence")
            for row in json.loads(PYTHON_AUDIT.read_text()).get("evidence_records", [])
        }
    go_ts_evidence = {}
    if GO_TS_AUDIT.is_file():
        go_ts_evidence = {
            (row.get("sdk"), row.get("public_path")): row
            for row in json.loads(GO_TS_AUDIT.read_text()).get("rows", [])
        }
    rows = []
    for item in checker.callable_rows(inventory):
        sdk = item["sdk"]
        mapping = item.get("mapping") or {}
        cap = mapping.get("rust_capability")
        sdk_paths = checker.sdk_sources(item, all_sources)
        rust_paths = [
            path for path in checker.rust_sources(item, capabilities, operations)
            if path.suffix == ".rs"
        ]
        bridge_source = checker.BRIDGES[sdk][0]
        item_kind = api_items.get(item["id"], {}).get("kind")
        capability_kind = (
            "abi_operation" if cap in operations
            else "capability_family" if cap in feature_ids
            else "unknown"
        )
        # Workflow builder methods only assemble a declarative JSON spec. Rust
        # validates and executes it later in Validate/Run; mapping every setter
        # to workflow.graph.validate hid that distinction.
        path = item.get("public_path", "")
        staged_workflow_methods = {
            "ish.DurableWorkflow.Entry", "ish.DurableWorkflow.AddStep",
            "ish.DurableWorkflow.AddStepWithOptions", "ish.DurableWorkflow.AddNode",
            "ish.DurableWorkflow.AddNodeWithOptions", "ish.DurableWorkflow.AddJoinStep",
            "ish.DurableWorkflow.AddJoinNode", "ish.DurableWorkflow.AddMapStep",
            "ish.DurableWorkflow.AddMapNode", "ish.DurableWorkflow.AddEdge",
            "ish.DurableWorkflow.AddParallel", "ish.DurableWorkflow.AddParallelEdges",
            "ish.DurableWorkflow.AddConditional", "ish.DurableWorkflow.AddConditionalEdges",
            "ish.DurableWorkflow.SetReducer", "ish.DurableWorkflow.MaxSteps",
            "ish.DurableWorkflow.WithMaxSteps", "ish.DurableWorkflow.CompensateOnFailure",
            "ish.DurableWorkflow.entry", "ish.DurableWorkflow.addStep",
            "ish.DurableWorkflow.addStepWithOptions", "ish.DurableWorkflow.addNode",
            "ish.DurableWorkflow.addNodeWithOptions", "ish.DurableWorkflow.addJoinStep",
            "ish.DurableWorkflow.addJoinNode", "ish.DurableWorkflow.addMapStep",
            "ish.DurableWorkflow.addMapNode", "ish.DurableWorkflow.addEdge",
            "ish.DurableWorkflow.addParallel", "ish.DurableWorkflow.addParallelEdges",
            "ish.DurableWorkflow.addConditional", "ish.DurableWorkflow.addConditionalEdges",
            "ish.DurableWorkflow.setReducer", "ish.DurableWorkflow.maxSteps",
            "ish.DurableWorkflow.withMaxSteps", "ish.DurableWorkflow.compensateOnFailure",
        }
        host_callback_methods = {
            "ish.AsyncDelegationFleet.RegisterSubagent",
            "ish.AsyncDelegationFleet.registerSubagent",
        }
        if sdk in {"go", "typescript"}:
            sdk_text = "\n".join(
                (ROOT / raw).read_text(errors="ignore")
                for raw in sorted(str(source.relative_to(ROOT)) for source in sdk_paths)
            )
            if path in staged_workflow_methods:
                invocation_kind = "staged_dto"
                invocation_note = "Local declarative spec assembly; Rust is reached by workflow Validate/Run."
            elif path in host_callback_methods:
                invocation_kind = "host_callback_registration"
                invocation_note = "Registers host executable/callback; host invokes it only when Rust requests execution."
            elif cap in operations and f'"{cap}"' in sdk_text:
                invocation_kind = "operation_reference_in_sdk_source"
                invocation_note = "Operation literal occurs in a listed SDK source file; this is not method-body proof."
            else:
                invocation_kind = "indirect_or_unverified"
                invocation_note = "No direct operation literal in listed source; delegated, callback, or family mapping needs body-level trace."
        else:
            invocation_kind = "not_audited_in_this_pass"
            invocation_note = "Method-body invocation mode not reviewed in the Go/TypeScript pass."
        row = {
            "id": item["id"],
            "sdk": sdk,
            "public_path": item.get("public_path"),
            "sdk_sources": sorted(str(path.relative_to(ROOT)) for path in sdk_paths),
            "bridge_source": bridge_source,
            "rust_capability": cap,
            "rust_capability_kind": capability_kind,
            "declaration_kind": item_kind,
            "invocation_kind": invocation_kind,
            "invocation_note": invocation_note,
            "rust_sources": sorted(str(path.relative_to(ROOT)) for path in rust_paths),
            "evidence_kind": "audited_declaration_to_implementation_path",
        }
        if sdk == "python":
            evidence = python_evidence.get(item["id"])
            row["call_evidence"] = {
                "kind": "python_source_audit",
                "evidence": evidence,
            }
            row["invocation_kind"] = (evidence or {}).get("kind", "unresolved")
            row["invocation_note"] = "Method-level path was captured by the Python source audit."
        elif sdk in {"go", "typescript"}:
            evidence = go_ts_evidence.get((sdk, item.get("public_path")), {})
            method_bodies = []
            for body in evidence.get("method_body_evidence", []):
                raw_source = body.get("source", "")
                try:
                    raw_source = str(Path(raw_source).resolve().relative_to(ROOT))
                except (ValueError, OSError):
                    pass
                method_bodies.append({
                    "source": raw_source,
                    "signature": body.get("signature"),
                    "body_excerpt": body.get("body"),
                    "body_sha256": body.get("body_sha256"),
                })
            detail = evidence.get("invocation_evidence", {})
            row["call_evidence"] = {
                "kind": "go_ts_source_audit",
                "evidence": {
                    "kind": detail.get("kind", "unresolved"),
                    "actual_operations": evidence.get("actual_operations", []),
                    "mapping_assessment": evidence.get("mapping_assessment"),
                },
                "method_body_evidence": method_bodies,
                "rust_dispatch_sources": {
                    operation: [
                        str(Path(source).resolve().relative_to(ROOT))
                        if Path(source).is_absolute() else source
                        for source in sources
                    ]
                    for operation, sources in evidence.get("rust_dispatch_sources", {}).items()
                },
            }
            row["invocation_kind"] = detail.get("kind", "unresolved")
            row["invocation_note"] = evidence.get("mapping_assessment", "No audited invocation result.")
        else:
            evidence = checker.method_call_evidence(item, sdk_paths, all_sources, operations)
            if evidence.get("kind") in {"direct_operation", "delegated_operation"}:
                evidence["body_evidence"] = [
                    {"source": evidence["source"], "symbol": evidence["symbol"]}
                ]
            row["call_evidence"] = evidence
            row["invocation_kind"] = evidence.get("kind", "unresolved")
            row["invocation_note"] = "C#/Java method-body source lookup; see call_evidence."
        previous = existing_records.get(item["id"])
        if previous and isinstance(previous.get("call_evidence"), dict):
            row["call_evidence"] = previous["call_evidence"]
            row["invocation_kind"] = previous.get("invocation_kind", row["invocation_kind"])
            row["invocation_note"] = previous.get("invocation_note", row["invocation_note"])
        rows.append(row)
    document = {
        "schema_version": 1,
        "description": (
            "Per-callable source evidence ledger linking each portable SDK declaration to its SDK body, "
            "binding or bridge, and Rust capability implementation. This is static source evidence, not "
            "an executable interprocedural call graph or proof of all runtime branches."
        ),
        "call_path_count": len(rows),
        "call_paths": rows,
    }
    OUTPUT.write_text(json.dumps(document, indent=2, ensure_ascii=False) + "\n")
    print(f"Wrote {len(rows)} declaration-to-bridge-to-Rust source records: {OUTPUT.relative_to(ROOT)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
