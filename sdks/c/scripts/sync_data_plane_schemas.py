#!/usr/bin/env python3
"""Keep crates/ish-data-plane/schemas/operation-schemas.json a projection of the ish-core catalog.

crates/ish-core/schemas/operation-schemas.json is the single source of truth for every operation contract. The
ish-data-plane crate cannot depend on ish-core, and its catalog validator (`validate_operation_catalog`) is unit-tested
against an embedded catalog, so it keeps a partial copy. That copy is not edited by hand: it holds the operations named
in its own `operations` list, taken verbatim from the ish-core catalog.

    sync_data_plane_schemas.py          rewrite the data-plane copy from ish-core
    sync_data_plane_schemas.py --check  exit 1 when the copy differs from what a rewrite would produce
"""

from __future__ import annotations

import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
CORE = ROOT / "crates/ish-core/schemas/operation-schemas.json"
COPY = ROOT / "crates/ish-data-plane/schemas/operation-schemas.json"


def projection() -> str:
    core = json.loads(CORE.read_text(encoding="utf-8"))
    copy = json.loads(COPY.read_text(encoding="utf-8"))
    missing = [op for op in copy["operations"] if op not in core["operations"]]
    if missing:
        raise SystemExit(f"data-plane catalog names operations absent from ish-core: {missing}")
    ops = {op: core["operations"][op] for op in copy["operations"]}
    out = dict(copy)
    out["operations"] = ops
    out["covered_operation_count"] = len(ops)
    return json.dumps(out, indent=2, ensure_ascii=True) + "\n"


def check() -> list[str]:
    """Return drift errors (empty when in sync)."""
    if COPY.read_text(encoding="utf-8") == projection():
        return []
    core = json.loads(CORE.read_text(encoding="utf-8"))["operations"]
    copy = json.loads(COPY.read_text(encoding="utf-8"))["operations"]
    bad = sorted(op for op in copy if copy[op] != core.get(op))
    return [
        f"{COPY.relative_to(ROOT)} drifted from {CORE.relative_to(ROOT)} (operations: {bad or 'formatting only'}); "
        "run python3 sdks/c/scripts/sync_data_plane_schemas.py"
    ]


def main() -> int:
    if "--check" in sys.argv[1:]:
        errors = check()
        for e in errors:
            print(f"error: {e}", file=sys.stderr)
        return 1 if errors else 0
    COPY.write_text(projection(), encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
