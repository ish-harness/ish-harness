#!/usr/bin/env python3
"""Inventory of the public declarations of all six SDKs, taken from the API locks.

Every SDK is generated from the one Rust-owned description (sdks/generator/describe/api.json). The inventory is therefore the API
lock of each SDK (sdks/generator/api/<sdk>.txt, one line per public declaration, written from the SDK's own compiled or imported
API by sdks/generator/api_lock.py), recorded here with its SHA-256, its declaration count and the numbers of types and members
of its canonical model (sdk_signature_model.py). check_conformance_coverage.py fails when this file does not inventory an SDK or
inventories a stale lock; run.py --require-surface-complete compares the counts with capabilities.json.

Usage: public_api_inventory.py            # rewrite public-api-surface.json and the counts in capabilities.json
       public_api_inventory.py --check    # fail when either is stale
"""

from __future__ import annotations

import hashlib
import json
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import sdk_signature_model as sm  # noqa: E402

OUTPUT = HERE / "public-api-surface.json"
CAPABILITIES = HERE / "capabilities.json"


def lock_inventory() -> dict:
    out = {}
    for sdk, model in sm.load_models().items():
        lock = sm.LOCKS / f"{sdk}.txt"
        text = lock.read_text(encoding="utf-8")
        out[sdk] = {
            "lock": lock.relative_to(sm.ROOT).as_posix(),
            "declarations": sum(1 for line in text.splitlines() if line.strip()),
            "types": len(model.types),
            "members": sum(len(t.members) for t in model.types.values()) + len(model.module.members),
            "sha256": hashlib.sha256(text.encode("utf-8")).hexdigest(),
        }
    if not out or any(not v["types"] or not v["members"] or not v["declarations"] for v in out.values()):
        raise ValueError("API inventory requires nonempty SDK locks")
    return out


def document() -> dict:
    locks = lock_inventory()
    return {
        "schema_version": 2,
        "authority": "The public API lock of each SDK (sdks/generator/api/<sdk>.txt), written from the SDK's own compiled or imported public API; every SDK is generated from sdks/generator/describe/api.json.",
        "api_item_count": sum(v["declarations"] for v in locks.values()),
        "public_type_count": sum(v["types"] for v in locks.values()),
        "public_member_count": sum(v["members"] for v in locks.values()),
        "sdk_locks": locks,
    }


def main(argv: list[str]) -> int:
    doc = document()
    text = json.dumps(doc, indent=2, sort_keys=True) + "\n"
    capabilities = json.loads(CAPABILITIES.read_text(encoding="utf-8"))
    inventory = capabilities["public_api_inventory"]
    counts = {key: doc[key] for key in ("api_item_count", "public_type_count", "public_member_count")}
    if "--check" in argv:
        stale = [name for name, ok in (("public-api-surface.json", OUTPUT.is_file() and OUTPUT.read_text(encoding="utf-8") == text),
                                       ("capabilities.json public_api_inventory counts", all(inventory.get(k) == v for k, v in counts.items())))
                 if not ok]
        if stale:
            print("stale: " + ", ".join(stale) + "; run sdks/conformance/public_api_inventory.py", file=sys.stderr)
            return 1
        print("public API inventory is current")
        return 0
    OUTPUT.write_text(text, encoding="utf-8")
    inventory.update(counts)
    CAPABILITIES.write_text(json.dumps(capabilities, indent=2) + "\n", encoding="utf-8")
    print(f"Wrote {OUTPUT.name}: {doc['api_item_count']} declarations in {len(doc['sdk_locks'])} SDK locks "
          f"({doc['public_type_count']} types, {doc['public_member_count']} members)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
