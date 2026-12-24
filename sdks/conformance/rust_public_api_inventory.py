#!/usr/bin/env python3
"""Extract the public Rust workspace API from rustdoc's machine-readable output.

Generate the rustdoc JSON first with:
CARGO_TARGET_DIR=target/rustdoc-json RUSTC_BOOTSTRAP=1 RUSTDOCFLAGS='-Z unstable-options --output-format json' \
  cargo doc --workspace --no-deps
(its own target directory: build scripts run under RUSTC_BOOTSTRAP record nightly-only features, and a stable build
sharing the directory would reuse that record and fail)

Every public declaration is classified in rust-public-api-map.json by rust_api_links.py: portable (linked to the
described API entry it implements, which conformance must exercise) or rust-specific (an approved reason tied to crates,
item kinds and modules, from rust-public-api-rules.json).  The map is derived, never hand-edited.

Regenerate everything (surface, map, capabilities.json) with one command, after `cargo doc` has written the JSON:
    python3 sdks/conformance/rust_public_api_inventory.py
Verify the committed files without rustdoc:
    python3 sdks/conformance/rust_public_api_inventory.py --check
After a regeneration, compare the files with the committed ones by declaration, count and classification (a moved line is no
difference); STAMP is a file touched before the regeneration, and files older than it are refused:
    python3 sdks/conformance/rust_public_api_inventory.py --compare-committed STAMP
"""

from __future__ import annotations

import argparse
import hashlib
import json
import subprocess
import sys
from collections import Counter
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import rust_api_links as links

import os

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]

DOCS = ROOT / "target" / "rustdoc-json" / "doc"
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


def without_item_numbers(value):
    """A signature with 0 for each number rustdoc gives the items it lists (fields, variants, impls): any added item renumbers them, so only
    how many there are is kept. A null member is left out: rustdoc versions differ in which ones they write."""
    if isinstance(value, list):
        return [0 if type(item) is int else without_item_numbers(item) for item in value]
    if isinstance(value, dict):
        return {key: without_item_numbers(item) for key, item in value.items() if item is not None}
    return value


def trait_impls(details: dict, index: dict) -> list[str]:
    """The trait impls of a type, each as its trait and, where it has any, the trait's arguments, the type's own arguments and the impl's
    parameters and bounds. Impls a crate gives to every type (`impl<T> Any for T`) are left out: they say nothing about this one."""
    found = []
    for impl_id in details.get("impls", []):
        impl = index.get(str(impl_id), {}).get("inner", {}).get("impl", {})
        if not impl.get("trait") or impl.get("blanket_impl"):
            continue
        said = {"arguments": impl["trait"].get("args"), "for": (impl["for"].get("resolved_path") or {}).get("args"),
                "generics": impl["generics"] if any(impl["generics"].values()) else None}
        said = without_item_numbers(normalize({key: value for key, value in said.items() if value}))
        text = ("!" if impl.get("is_negative") else "") + impl["trait"]["path"]
        found.append(text + (" " + json.dumps(said, sort_keys=True, separators=(",", ":")) if said else ""))
    return sorted(found)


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
    parent_of = {}

    def visit(item_id, *, reexported=False, parent=None):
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
        parent_of[item_id] = parent
        name = item.get("name")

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
                    visit(field_id, parent=name)
            for variant_id in details.get("variants", []):
                visit(variant_id, reexported=True, parent=name)
            for impl_id in details.get("impls", []):
                impl = index.get(str(impl_id), {})
                impl_details = impl.get("inner", {}).get("impl", {})
                # Do not count methods supplied by external traits (Clone,
                # Debug, and similar blanket API); inherent methods are part
                # of the crate's own public surface.
                if impl_details.get("trait") is None:
                    for member_id in impl_details.get("items", []):
                        visit(member_id, parent=name)
        elif kind == "impl":
            for member_id in inner["impl"].get("items", []):
                visit(member_id, parent=parent)
        elif kind == "trait":
            for member_id in inner["trait"].get("items", []):
                visit(member_id, reexported=True, parent=name)
        elif kind == "variant":
            for field_id in inner["variant"].get("fields", []):
                visit(field_id, parent=f"{parent}::{name}")

    visit(root_id)
    return [(index[item_id], parent_of[item_id]) for item_id in reached]


def extract_rows() -> tuple[list[dict], list[str]]:
    rows = []
    packages = []
    for path in sorted(DOCS.glob("ish_*.json")):
        document = json.loads(path.read_text())
        index = {str(item_id): item for item_id, item in document.get("index", {}).items()}
        package = path.stem
        packages.append(package)
        for item, parent in reachable_public_items(document):
            inner = normalize(item.get("inner", {}))
            kind = next(iter(inner), "unknown")
            span = item.get("span") or {}
            # rustdoc writes Windows source paths with backslashes; ids and sources use POSIX paths.
            filename = str(span.get("filename", "")).replace("\\", "/")
            if filename.startswith("/") and "/out/" in filename:
                # Code a build script writes into OUT_DIR (an absolute, machine-specific path): name it by the file alone.
                filename = "$OUT_DIR/" + filename.rsplit("/", 1)[-1]
            line = (span.get("begin") or [None])[0]
            signature = inner.get(kind, {})
            stable_value = json.dumps(signature, sort_keys=True, separators=(",", ":"))
            identity = "\0".join((package, filename, str(line), kind, item.get("name") or "", stable_value))
            rows.append({
                "id": hashlib.sha256(identity.encode()).hexdigest(),
                "crate": package,
                "name": item.get("name"),
                "parent": parent,
                "kind": kind,
                "source": filename,
                "line": line,
                "signature": signature,
                "documentation_present": bool(item.get("docs")),
            })
            if kind in ("struct", "union", "enum"):
                rows[-1]["trait_impls"] = trait_impls(item["inner"][kind], index)
    rows.sort(key=lambda row: (row["crate"], row["source"], row["kind"], row["name"] or "", row["id"]))
    ids = [row["id"] for row in rows]
    if len(ids) != len(set(ids)):
        raise RuntimeError("Rust public API inventory generated duplicate stable IDs")
    if not rows:
        # An empty or missing rustdoc folder is not a surface of no declarations: refuse it instead of writing a complete map of 0 items.
        raise ValueError(f"no public Rust declarations in {DOCS} ({len(packages)} ish_*.json files): run `cargo doc` as the module docstring says")
    return rows, packages


def reached_by_all_sdks() -> set[str]:
    """Operations every SDK's conformance run reached (the committed operation-conformance.json matrix)."""
    matrix = json.loads((HERE / "operation-conformance.json").read_text())["operations"]
    return {op for op, sdks in matrix.items() if set(sdks) >= set(links.HOSTS)}


def evaluate(rows, mapping, api, rules, reached_all, codes):
    """(problems, portable_unexercised, counts by crate, ids of invalid entries) of a map over the surface rows."""
    problems: list[str] = links.check_rules(api, rules)
    unexercised: list[str] = []
    bad: set[str] = set()
    ids = {row["id"] for row in rows}
    for stale in sorted(set(mapping) - ids):
        problems.append(f"map entry {stale[:12]} is not a current public declaration")
    for row in rows:
        entry_problems, requirement = links.check_entry(row, mapping.get(row["id"]), api, rules)
        problems.extend(entry_problems)
        if entry_problems:
            bad.add(row["id"])
        if requirement is not None and not entry_problems and not links.requirement_met(requirement, reached_all, codes):
            unexercised.append(row["id"])
    counts: dict = {}
    for row in rows:
        entry = mapping.get(row["id"]) or {}
        key = entry.get("classification", "unclassified")
        counts.setdefault(row["crate"], Counter())[key] += 1
    return problems, unexercised, {crate: dict(c) for crate, c in sorted(counts.items())}, bad


def build_map(rows, api, rules) -> dict:
    mapping = {}
    for row in rows:
        entry = links.derive(row, api, rules)
        if entry is not None:
            mapping[row["id"]] = entry
    return mapping


def summary(rows, mapping, by_crate) -> dict:
    total = Counter(entry["classification"] for entry in mapping.values())
    reasons = Counter(entry["reason"] for entry in mapping.values() if entry["classification"] == "rust-specific")
    kinds = Counter(entry["link"]["kind"] for entry in mapping.values() if entry["classification"] == "portable")
    return {
        "portable_item_count": total["portable"],
        "rust_specific_item_count": total["rust-specific"],
        "classification_by_crate": by_crate,
        "portable_link_kind_counts": dict(sorted(kinds.items())),
        "rust_specific_reason_counts": dict(sorted(reasons.items())),
    }


def write_outputs(rows, packages, mapping, bad, unexercised, by_crate, rule_problems=()) -> None:
    ids = [row["id"] for row in rows]
    complete = not bad and not rule_problems and not unexercised and len(mapping) == len(rows)
    output = {
        "schema_version": 2,
        "authority": "rustdoc JSON generated from every ish-* workspace library",
        "complete_mapping": complete,
        "mapping_note": "Every Rust declaration is portable (linked to a described API entry that conformance exercises) or rust-specific with an approved reason (rust-public-api-rules.json).",
        "packages": packages,
        "public_item_count": len(rows),
        "surface_fingerprint": hashlib.sha256("\n".join(ids).encode()).hexdigest(),
        "mapped_item_count": len(rows) - len(bad) - (len(rows) - len(mapping)),
        "unmapped_item_count": len(bad) + (len(rows) - len(mapping)),
        "kind_counts": dict(sorted(Counter(row["kind"] for row in rows).items())),
        "items": rows,
    }
    OUTPUT.write_text(json.dumps(output, indent=2, sort_keys=True) + "\n")
    MAPPING.write_text(json.dumps({"schema_version": 2, "items": dict(sorted(mapping.items()))}, indent=2) + "\n")
    capabilities = json.loads(CAPABILITIES.read_text())
    inventory = capabilities["rust_public_api_inventory"]
    inventory.update({
        "status": "complete" if complete else "incomplete",
        "package_count": len(packages),
        "public_item_count": len(rows),
        "mapped_item_count": output["mapped_item_count"],
        "unmapped_item_count": output["unmapped_item_count"],
        "unexercised_portable_count": len(unexercised),
        "surface_fingerprint": output["surface_fingerprint"],
        "rules_file": "rust-public-api-rules.json",
        **summary(rows, mapping, by_crate),
    })
    CAPABILITIES.write_text(json.dumps(capabilities, indent=2) + "\n")


def context():
    api = links.load_api()
    rules = links.load_rules()
    codes = links.case_codes(json.loads((HERE / "cases.json").read_text()))
    return api, rules, codes, reached_by_all_sdks()


def generate() -> int:
    rows, packages = extract_rows()
    api, rules, codes, reached_all = context()
    mapping = build_map(rows, api, rules)
    problems, unexercised, by_crate, bad = evaluate(rows, mapping, api, rules, reached_all, codes)
    write_outputs(rows, packages, mapping, bad, unexercised, by_crate, links.check_rules(api, rules))
    print(f"Wrote {OUTPUT}: {len(rows)} public Rust declarations in {len(packages)} crates")
    print(f"classified {len(mapping)}; invalid entries {len(bad)}; portable but unexercised {len(unexercised)}")
    for crate, counts in by_crate.items():
        print(f"  {crate}: {counts}")
    for problem in problems[:20]:
        print("problem:", problem, file=sys.stderr)
    return 1 if bad or unexercised or links.check_rules(api, rules) else 0


def check() -> int:
    """Verify the committed surface, map and capabilities without rustdoc."""
    api, rules, codes, reached_all = context()
    surface = json.loads(OUTPUT.read_text())
    rows = surface["items"]
    if not rows:
        raise ValueError(f"{OUTPUT.name} lists no public Rust declarations; regenerate it from the rustdoc JSON")
    mapping = json.loads(MAPPING.read_text()).get("items", {})
    problems, unexercised, by_crate, bad = evaluate(rows, mapping, api, rules, reached_all, codes)
    inventory = json.loads(CAPABILITIES.read_text())["rust_public_api_inventory"]
    ids = [row["id"] for row in rows]
    if hashlib.sha256("\n".join(ids).encode()).hexdigest() != surface.get("surface_fingerprint") or inventory.get("surface_fingerprint") != surface.get("surface_fingerprint"):
        problems.append("surface fingerprint is stale; run rust_public_api_inventory.py")
    if inventory.get("public_item_count") != len(rows):
        problems.append("capabilities.json public_item_count is stale")
    expected = summary(rows, mapping, by_crate)
    for key, value in expected.items():
        if inventory.get(key) != value:
            problems.append(f"capabilities.json {key} is stale; run rust_public_api_inventory.py")
    for row_id in unexercised:
        row = next(r for r in rows if r["id"] == row_id)
        problems.append(f"{row['crate']}::{row.get('name')} ({row['source']}:{row['line']}) is portable but its linked operations are not exercised by all six SDKs")
    if problems:
        for problem in problems[:50]:
            print("rust public API map:", problem, file=sys.stderr)
        print(f"rust public API map: {len(problems)} problem(s)", file=sys.stderr)
        return 1
    print(f"rust public API map is current: {len(rows)} declarations, {expected['portable_item_count']} portable, "
          f"{expected['rust_specific_item_count']} rust-specific")
    return 0


def declarations(surface: dict, mapping: dict) -> dict[tuple, list[str]]:
    """What a surface and its map say, apart from line and item numbers: each declaration with its classifications, and each trait impl of a
    type."""
    found: dict[tuple, list[str]] = {}
    for row in surface["items"]:
        signature = json.dumps(without_item_numbers(row["signature"]), sort_keys=True)
        name = row["name"] or (row["signature"].get("name") if row["kind"] == "use" else None) or ""
        key = (row["crate"], row["source"], row["kind"], row["parent"] or "", name, signature)
        found.setdefault(key, []).append(json.dumps(mapping["items"].get(row["id"]), sort_keys=True))
        for impl in row.get("trait_impls", []):
            found.setdefault((row["crate"], row["source"], f"impl {impl} for", row["parent"] or "", name, ""), []).append("impl")
    return {key: sorted(entries) for key, entries in found.items()}


def differences(committed: tuple[dict, dict, dict], current: tuple[dict, dict, dict]) -> list[str]:
    """How the committed (surface, map, capabilities) differ from the current ones, one line per declaration or count."""
    problems = []
    old, new = (declarations(surface, mapping) for surface, mapping, _ in (committed, current))
    for key in sorted(old.keys() | new.keys()):
        before, now = old.get(key, []), new.get(key, [])
        crate, source, kind, parent, name, _ = key
        what = f"{kind} {'::'.join(part for part in (crate, parent, name) if part)} ({source})"
        if len(before) > len(now):
            problems.append(f"committed, but not in the crates: {what}")
        elif len(before) < len(now):
            problems.append(f"in the crates, but not committed: {what}")
        elif before != now:
            problems.append(f"classified differently: {what}")
    # The fingerprint is of the row ids, which hold line numbers.
    counts = [{key: value for key, value in capabilities["rust_public_api_inventory"].items() if key != "surface_fingerprint"}
              for _, _, capabilities in (committed, current)]
    for key in sorted(counts[0].keys() | counts[1].keys()):
        if counts[0].get(key) != counts[1].get(key):
            problems.append(f"capabilities.json {key}: committed {counts[0].get(key)}, now {counts[1].get(key)}")
    return problems


def compare_committed(stamp: Path) -> int:
    """Fail unless the regenerated files say what the files of the checked-out commit say."""
    paths = (OUTPUT, MAPPING, CAPABILITIES)
    old = [path.name for path in paths if path.stat().st_mtime_ns < stamp.stat().st_mtime_ns]
    if old:
        print(f"rust public API inventory: not regenerated by this run: {', '.join(old)}", file=sys.stderr)
        return 1

    def committed(path):
        return json.loads(subprocess.run(["git", "show", f"HEAD:./{path.name}"], cwd=HERE, check=True, capture_output=True).stdout)

    problems = differences(tuple(map(committed, paths)), tuple(json.loads(path.read_text()) for path in paths))
    for problem in problems:
        print("rust public API inventory:", problem, file=sys.stderr)
    if problems:
        print(f"rust public API inventory: the committed files are stale ({len(problems)} differences); regenerate them on Linux x86-64 "
              "with the toolchain of RUST_TOOLCHAIN (sdks/conformance/README.md)", file=sys.stderr)
        return 1
    print("rust public API inventory: the committed files list the declarations of this tree")
    return 0


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter, allow_abbrev=False)
    parser.add_argument("--check", action="store_true", help="verify the committed files; write nothing")
    parser.add_argument("--compare-committed", type=Path, metavar="STAMP", help="compare the regenerated files with the committed ones; write nothing")
    args = parser.parse_args(argv)
    if args.compare_committed is not None:
        return compare_committed(args.compare_committed)
    return check() if args.check else generate()


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
