#!/usr/bin/env python3
"""Extract the public Rust workspace API from rustdoc's machine-readable output.

Generate the rustdoc JSON first with:
RUSTC_BOOTSTRAP=1 RUSTDOCFLAGS='-Z unstable-options --output-format json' \
  cargo doc --workspace --no-deps

This inventory is evidence for the Rust side of the SDK audit. It intentionally
does not claim that every item has been mapped to a portable contract.
"""

from __future__ import annotations

import hashlib
import json
from collections import Counter
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
import os

DOCS = Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target") / "doc"
OUTPUT = Path(__file__).resolve().parent / "rust-public-api-surface.json"
MAPPING = Path(__file__).resolve().parent / "rust-public-api-map.json"
CAPABILITIES = Path(__file__).resolve().parent / "capabilities.json"


def normalize(value):
    """Remove rustdoc's build-local numeric IDs while preserving type paths."""
    if isinstance(value, list):
        return [normalize(item) for item in value]
    if isinstance(value, dict):
        result = {}
        for key, item in value.items():
            if key in {"id", "crate_id"}:
                continue
            result[key] = normalize(item)
        return result
    return value


def reachable_public_items(document):
    """Return rustdoc items reachable from the public crate root.

    rustdoc JSON also contains public declarations under private modules and
    impl blocks that are not themselves consumer-facing. Follow public module
    paths and re-exports, then include public fields, enum variants, trait
    members, and inherent methods of exported types.
    """
    index = {str(item_id): item for item_id, item in document.get("index", {}).items()}
    root_id = str(document.get("root"))
    reached = set()

    def visit(item_id, *, reexported=False):
        item_id = str(item_id)
        item = index.get(item_id)
        if item is None or item_id in reached:
            return
        inner = item.get("inner", {})
        kind = next(iter(inner), None)
        is_public = item.get("visibility") == "public"
        if not is_public and not reexported:
            return
        reached.add(item_id)

        if kind == "module":
            for child_id in inner["module"].get("items", []):
                visit(child_id)
        elif kind == "use":
            target = inner["use"].get("id")
            if target is not None:
                visit(target, reexported=True)
        elif kind in ("struct", "union", "enum"):
            details = inner[kind]
            shape = details.get("kind", {})
            if not isinstance(shape, dict):
                shape = {}
            plain_fields = shape.get("plain", {})
            if isinstance(plain_fields, dict):
                field_ids = list(plain_fields.get("fields", []))
            else:
                field_ids = []
            tuple_fields = shape.get("tuple", [])
            if isinstance(tuple_fields, list):
                field_ids.extend(tuple_fields)
            for field_id in field_ids:
                if field_id is not None:
                    visit(field_id)
            for variant_id in details.get("variants", []):
                visit(variant_id, reexported=True)
            for impl_id in details.get("impls", []):
                impl = index.get(str(impl_id), {})
                impl_details = impl.get("inner", {}).get("impl", {})
                # Do not count methods supplied by external traits (Clone,
                # Debug, and similar blanket API); inherent methods are part
                # of the crate's own public surface.
                if impl_details.get("trait") is None:
                    for member_id in impl_details.get("items", []):
                        visit(member_id)
        elif kind == "impl":
            for member_id in inner["impl"].get("items", []):
                visit(member_id)
        elif kind == "trait":
            for member_id in inner["trait"].get("items", []):
                visit(member_id, reexported=True)
        elif kind == "variant":
            for field_id in inner["variant"].get("fields", []):
                visit(field_id)

    visit(root_id)
    return [index[item_id] for item_id in reached]


def main() -> None:
    rows = []
    packages = []
    for path in sorted(DOCS.glob("ish_*.json")):
        document = json.loads(path.read_text())
        package = path.stem
        packages.append(package)
        for item in reachable_public_items(document):
            inner = normalize(item.get("inner", {}))
            kind = next(iter(inner), "unknown")
            span = item.get("span") or {}
            # rustdoc writes Windows source paths with backslashes; ids and sources use POSIX paths.
            filename = str(span.get("filename", "")).replace("\\", "/")
            line = (span.get("begin") or [None])[0]
            signature = inner.get(kind, {})
            stable_value = json.dumps(signature, sort_keys=True, separators=(",", ":"))
            identity = "\0".join((package, filename, str(line), kind, item.get("name") or "", stable_value))
            rows.append({
                "id": hashlib.sha256(identity.encode()).hexdigest(),
                "crate": package,
                "name": item.get("name"),
                "kind": kind,
                "source": filename,
                "line": line,
                "signature": signature,
                "documentation_present": bool(item.get("docs")),
            })

    rows.sort(key=lambda row: (row["crate"], row["source"], row["kind"], row["name"] or "", row["id"]))
    ids = [row["id"] for row in rows]
    if len(ids) != len(set(ids)):
        raise RuntimeError("Rust public API inventory generated duplicate stable IDs")

    mapping = json.loads(MAPPING.read_text()).get("items", {}) if MAPPING.is_file() else {}
    current_ids = set(ids)
    stale_ids = set(mapping) - current_ids
    if stale_ids and OUTPUT.is_file():
        previous_rows = json.loads(OUTPUT.read_text()).get("items", [])
        previous_by_id = {row["id"]: row for row in previous_rows}
        current_by_stable_path = {}
        for row in rows:
            identity = (
                row["crate"], row["source"], row["kind"], row["name"],
                json.dumps(row["signature"], sort_keys=True, separators=(",", ":")),
            )
            current_by_stable_path.setdefault(identity, []).append(row["id"])
        migrated = []
        for old_id in stale_ids:
            old = previous_by_id.get(old_id)
            if old is None:
                continue
            identity = (
                old["crate"], old["source"], old["kind"], old["name"],
                json.dumps(old["signature"], sort_keys=True, separators=(",", ":")),
            )
            candidates = current_by_stable_path.get(identity, [])
            if len(candidates) == 1 and candidates[0] not in mapping:
                mapping[candidates[0]] = mapping.pop(old_id)
                migrated.append((old_id, candidates[0]))
                continue
            # rustdoc's normalized signatures still contain references to
            # other rustdoc item IDs (for example a struct's field/impl IDs).
            # Those IDs shift when an unrelated declaration is added, and
            # source line numbers shift when code is inserted above a public
            # item. Migrate only when crate + source + kind + name identifies
            # exactly one current declaration; ambiguous overload-like groups
            # remain stale and require manual reconciliation.
            path_identity = (old["crate"], old["source"], old["kind"], old["name"])
            path_candidates = [
                row for row in rows
                if (row["crate"], row["source"], row["kind"], row["name"]) == path_identity
            ]
            if len(path_candidates) == 1 and path_candidates[0]["id"] not in mapping:
                mapping[path_candidates[0]["id"]] = mapping.pop(old_id)
                migrated.append((old_id, path_candidates[0]["id"]))
                continue
            # Enum variants can share a name in the same source file (for
            # example, `Execute` in two public enums). Rustdoc's numeric item
            # references shift across target triples, while the declaration's
            # source line remains target-independent. Use it only to resolve
            # that otherwise ambiguous source/name match.
            line_identity = (*path_identity, old.get("line"))
            line_candidates = [
                row for row in rows
                if (
                    row["crate"], row["source"], row["kind"], row["name"], row["line"]
                ) == line_identity
            ]
            if len(line_candidates) == 1 and line_candidates[0]["id"] not in mapping:
                mapping[line_candidates[0]["id"]] = mapping.pop(old_id)
                migrated.append((old_id, line_candidates[0]["id"]))
        # When multiple public declarations share the same crate/source/kind/
        # name (for example two `run` methods), source insertions shift every
        # line and make the individual match ambiguous. Preserve the existing
        # mappings by pairing the complete old and current groups in source
        # order. Only do this when both groups have the same cardinality and
        # none of the current declarations is already mapped.
        remaining_stale = set(mapping) - current_ids
        old_groups = {}
        for old_id in remaining_stale:
            old = previous_by_id.get(old_id)
            if old is not None:
                key = (old["crate"], old["source"], old["kind"], old["name"])
                old_groups.setdefault(key, []).append((old["line"], old_id))
        for key, old_group in old_groups.items():
            candidates = [
                row for row in rows
                if (row["crate"], row["source"], row["kind"], row["name"]) == key
                and row["id"] not in mapping
            ]
            if len(old_group) == len(candidates) and len(candidates) > 1:
                for (_, old_id), row in zip(sorted(old_group), sorted(candidates, key=lambda item: item["line"])):
                    mapping[row["id"]] = mapping.pop(old_id)
                    migrated.append((old_id, row["id"]))
        stale_ids = set(mapping) - current_ids
        # A removed public declaration no longer needs a classification entry.
        # Keep the checked-in mapping synchronized with the current rustdoc
        # surface so deliberate API removals do not fail inventory generation.
        if stale_ids:
            for stale_id in stale_ids:
                mapping.pop(stale_id, None)
            MAPPING.write_text(json.dumps({"schema_version": 1, "items": mapping}, indent=2) + "\n")
            stale_ids.clear()
        if migrated:
            MAPPING.write_text(json.dumps({"schema_version": 1, "items": mapping}, indent=2) + "\n")
    if stale_ids:
        raise RuntimeError(f"Rust API map contains stale declaration IDs: {sorted(stale_ids)[:20]}")
    contracts = {
        item["id"]
        for item in json.loads(CAPABILITIES.read_text()).get("portable_contracts", [])
    }
    unmapped = []
    for row in rows:
        record = mapping.get(row["id"])
        if not record:
            unmapped.append(row["id"])
        elif record.get("classification") == "portable":
            linked = record.get("contract_ids", [])
            if (not record.get("rust_capability") or not linked
                    or set(linked) - contracts or not record.get("error_behavior")
                    or not record.get("side_effects")):
                unmapped.append(row["id"])
        elif record.get("classification") == "rust-specific":
            if not record.get("reason"):
                unmapped.append(row["id"])
        else:
            unmapped.append(row["id"])

    output = {
        "schema_version": 1,
        "authority": "rustdoc JSON generated from every ish-* workspace library",
        "complete_mapping": not unmapped,
        "mapping_note": "Every Rust declaration must map to portable contracts or an explicitly Rust-specific API.",
        "packages": packages,
        "public_item_count": len(rows),
        "surface_fingerprint": hashlib.sha256("\n".join(ids).encode()).hexdigest(),
        "mapped_item_count": len(rows) - len(unmapped),
        "unmapped_item_count": len(unmapped),
        "kind_counts": dict(sorted(Counter(row["kind"] for row in rows).items())),
        "items": rows,
    }
    OUTPUT.write_text(json.dumps(output, indent=2, sort_keys=True) + "\n")
    capabilities = json.loads(CAPABILITIES.read_text())
    inventory = capabilities["rust_public_api_inventory"]
    inventory.update({
        "status": "complete" if not unmapped else "enumerated-unmapped",
        "package_count": len(packages),
        "public_item_count": len(rows),
        "mapped_item_count": len(rows) - len(unmapped),
        "unmapped_item_count": len(unmapped),
        "surface_fingerprint": output["surface_fingerprint"],
    })
    CAPABILITIES.write_text(json.dumps(capabilities, indent=2) + "\n")
    print(f"Wrote {OUTPUT}: {len(rows)} public Rust declarations in {len(packages)} crates")


if __name__ == "__main__":
    main()
