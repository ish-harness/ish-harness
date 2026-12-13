#!/usr/bin/env python3
"""Build the canonical SDK surface and its evidence inventory.

The public API locks remain the input inventory until phase 3 makes this surface
the emitter input.  This program deliberately imports the parity gate so there
is only one normalization rule for names, call forms, handlers, and options.
"""

from __future__ import annotations

import importlib.util
import json
import re
import sys
from collections import defaultdict
from pathlib import Path


ROOT = Path(__file__).resolve().parents[3]
HERE = Path(__file__).resolve().parent
PARITY = ROOT / "sdks/conformance/check_sdk_feature_parity.py"
SDKS = ("python", "typescript", "go", "csharp", "java")


def load_parity():
    spec = importlib.util.spec_from_file_location("sdk_feature_parity", PARITY)
    if spec is None or spec.loader is None:
        raise SystemExit(f"cannot import {PARITY}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def norm(value: str) -> str:
    return re.sub(r"[^0-9a-z]", "", value.lower())


def snake(value: str) -> str:
    value = re.sub(r"([A-Z]+)([A-Z][a-z])", r"\1_\2", value)
    value = re.sub(r"([a-z0-9])([A-Z])", r"\1_\2", value)
    return re.sub(r"[^0-9A-Za-z]+", "_", value).strip("_").lower()


def source_member(public_path: str) -> tuple[str, str]:
    parts = public_path.split(".")
    if not parts:
        return "", ""
    return (norm(parts[-2]) if len(parts) > 1 else "", norm(parts[-1]))


def operation_evidence() -> tuple[dict, dict]:
    doc = json.loads((ROOT / "sdks/conformance/source-ownership-map.json").read_text())
    exact: dict[tuple[str, str, str], list[dict]] = defaultdict(list)
    loose: dict[tuple[str, str], list[dict]] = defaultdict(list)
    for row in doc["call_paths"]:
        if row.get("rust_capability_kind") != "abi_operation":
            continue
        owner, member = source_member(row["public_path"])
        item = {
            "operation": row["rust_capability"],
            "public_path": row["public_path"],
            "sdk_sources": row.get("sdk_sources", []),
            "rust_sources": row.get("rust_sources", []),
            "evidence_kind": row.get("evidence_kind"),
        }
        exact[(row["sdk"], owner, member)].append(item)
        loose[(row["sdk"], member)].append(item)
    return exact, loose


def choose_evidence(feature_id: str, sdk: str, exact: dict, loose: dict) -> list[dict]:
    owner, dot, member = feature_id.partition(".")
    member = member if dot else owner
    owner = owner if dot else ""
    rows = exact.get((sdk, norm(owner), norm(member)), [])
    if not rows:
        candidates = loose.get((sdk, norm(member)), [])
        operations = {row["operation"] for row in candidates}
        rows = candidates if len(operations) == 1 else []
    seen = set()
    result = []
    for row in rows:
        key = (row["operation"], row["public_path"])
        if key not in seen:
            seen.add(key)
            result.append(row)
    return result


def rust_defaults(operation: str | None, form: dict) -> list[dict]:
    """Defaults are references, never copied values."""
    return [
        {
            "option": option,
            "owner": "rust",
            "reference": (
                f"crates/ish-core/schemas/operation-schemas.json#/operations/{operation}/request_schema"
                if operation
                else "Rust implementation or canonical data contract; no SDK default"
            ),
            "rule": "Omission is preserved across the binding; Rust resolves any default.",
        }
        for option in form.get("options", [])
    ]


def feature_description(feature: dict, operations: list[str]) -> str:
    fid = feature["id"]
    if operations:
        return f"Exposes {fid} through Rust operation(s) {', '.join(operations)}."
    if feature["kind"] == "type":
        return f"Declares the canonical {fid} value, callback, error, or handle contract."
    if feature["kind"] == "field":
        return f"Carries the canonical {fid} value without SDK-owned normalization or defaults."
    return f"Exposes {fid}; host code may only marshal values, callbacks, cancellation, streams, or handles."


def main() -> int:
    parity = load_parity()
    declarations = parity.load_decls(parity.LOCKS)
    languages = {sdk: parity.Language(sdk, declarations[sdk]) for sdk in SDKS}
    symbols, unparsed = parity.symbols(declarations)
    symbols = parity.equivalents(parity.option_sets(symbols, languages))
    features, per_sdk = parity.features_of(symbols)
    if any(unparsed.values()):
        bad = [f"{sdk}: {d.raw}" for sdk in SDKS for d in unparsed[sdk]]
        raise SystemExit("unparsed public declarations:\n" + "\n".join(bad))

    manifest = json.loads((ROOT / "sdks/c/abi/operations.json").read_text())
    operation_set = set(manifest["operations"])
    error_doc = json.loads((ROOT / "crates/ish-core/schemas/error-codes.json").read_text())
    exact, loose = operation_evidence()

    by_feature_symbols: dict[str, dict[str, list]] = defaultdict(lambda: defaultdict(list))
    for sdk, items in symbols.items():
        for item in items:
            by_feature_symbols[item.feature][sdk].append(item)

    inventory_features = []
    surface_features = []
    objects: dict[str, dict] = {}
    unique_features = []
    for fid, feature in features.items():
        present = sorted(per_sdk[fid])
        feature_symbols = [item for sdk in present for item in by_feature_symbols[fid][sdk]]
        parity_owner, dot, parity_member = fid.partition(".")
        if not dot:
            parity_member = parity_owner
        member_names = [
            item.decl.name for item in feature_symbols
            if item.decl.name and norm(item.decl.name.removesuffix("Async")) == norm(parity_member)
        ]
        canonical_name = snake(member_names[0]) if member_names else snake(parity_member)
        owner_key = feature["object"] or "module"
        owner_names = [
            item.decl.owner for item in feature_symbols
            if item.decl.owner and norm(item.decl.owner) == norm(owner_key)
        ]
        if feature["kind"] == "type":
            owner_names += [
                item.decl.name for item in feature_symbols
                if item.decl.name and norm(item.decl.name) == norm(owner_key)
            ]
        canonical_owner = snake(owner_names[0]) if owner_names else snake(owner_key)
        canonical_id = canonical_name if feature["kind"] == "type" else f"{canonical_owner}.{canonical_name}"
        evidence = {sdk: choose_evidence(fid, sdk, exact, loose) for sdk in present}
        operations = sorted({row["operation"] for rows in evidence.values() for row in rows if row["operation"] in operation_set})
        raw = {
            sdk: sorted({item.decl.raw for item in by_feature_symbols[fid][sdk]})
            for sdk in present
        }
        behavior = (
            {"owner": "rust", "operations": operations, "evidence": evidence}
            if operations
            else {
                "owner": "host_adapter_or_data_contract",
                "operations": [],
                "evidence": evidence,
                "constraint": "No portable decisions, validation, or defaults may be implemented here.",
            }
        )
        classification = "shared"
        if len(present) == 1:
            classification = "real_behavior_or_contract"
            unique_features.append({
                "feature": canonical_id,
                "parity_id": fid,
                "sdk": present[0],
                "classification": classification,
                "evidence": (
                    f"Rust operation(s): {', '.join(operations)}"
                    if operations
                    else "Public lock declaration retained as canonical contract; no alias or no-op evidence."
                ),
            })
        inventory_features.append({
            "id": canonical_id,
            "parity_id": fid,
            "canonical_name": canonical_name,
            "object": canonical_owner,
            "kind": feature["kind"],
            "description": feature_description(feature, operations),
            "present_in_sdks": present,
            "classification": classification,
            "behavior": behavior,
            "declaration_evidence": raw,
        })

        forms = {}
        for name, form in feature["forms"].items():
            forms[name] = {
                "options": form["options"],
                "cancellation": "native primitive" if feature["kind"] == "member" else "none",
                "rust_defaults": rust_defaults(operations[0] if len(operations) == 1 else None, form),
            }
        entry = {
            "id": canonical_id,
            "parity_id": fid,
            "name": canonical_name,
            "object": canonical_owner,
            "kind": feature["kind"],
            "forms": forms,
            "handler_kinds": sorted({part.split("/")[-1] for part in forms if "/" in part}),
            "rust_operations": operations,
            "errors": {
                "catalog": "crates/ish-core/schemas/error-codes.json#/codes",
                "codes": "operation-defined stable Rust codes; hosts must not classify message text",
            },
        }
        surface_features.append(entry)
        obj = objects.setdefault(canonical_owner, {"name": canonical_owner, "features": []})
        obj["features"].append(canonical_id)

    error_codes = sorted(error_doc["codes"])
    surface = {
        "$schema": "schema.json",
        "schema_version": 1,
        "authority": "canonical language-neutral public SDK surface",
        "source_inventory": [
            "sdks/generator/api/{python,typescript,go,csharp,java}.txt",
            "sdks/conformance/public-api-surface.json",
            "sdks/conformance/source-ownership-map.json",
        ],
        "abi": {"version": manifest["abi_version"], "operation_count": manifest["operation_count"]},
        "agent_request_contract": {
            "type": "agent_request",
            "applies_to": ["agent.run", "agent.stream", "agent.stream_sse", "agent.with_policy", "ish_client equivalents"],
            "rule": "All forms take the same canonical request fields; only callback/cancellation transport differs.",
            "rust_compose_operation": "agent.request.compose",
            "rust_planner_operation": "agent.request.plan",
        },
        "error_catalog": {"source": "crates/ish-core/schemas/error-codes.json", "codes": error_codes},
        "object_count": len(objects),
        "feature_count": len(surface_features),
        "objects": [objects[name] for name in sorted(objects)],
        "features": surface_features,
    }
    inventory = {
        "schema_version": 1,
        "feature_count": len(inventory_features),
        "one_sdk_feature_count": len(unique_features),
        "removed_alias_or_noop_count": 0,
        "removed_aliases_or_noops": [],
        "one_sdk_classifications": unique_features,
        "features": inventory_features,
    }
    (HERE / "surface.json").write_text(json.dumps(surface, indent=2) + "\n")
    (HERE / "inventory.json").write_text(json.dumps(inventory, indent=2) + "\n")
    print(f"wrote {len(objects)} objects, {len(surface_features)} features, {len(unique_features)} one-SDK features")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
