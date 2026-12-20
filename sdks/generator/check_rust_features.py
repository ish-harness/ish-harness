#!/usr/bin/env python3
"""The Rust SDK crate's default features never include `conformance-internals` (the runner's internal access is not part of the published API)."""
from __future__ import annotations

import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def closure(features: dict, names: list[str], seen: set[str]) -> set[str]:
    for name in names:
        if name in seen:
            continue
        seen.add(name)
        closure(features, [f for f in features.get(name, []) if "/" not in f and not f.startswith("dep:")], seen)
    return seen


def main() -> int:
    manifest = tomllib.loads((ROOT / "crates/ish-harness/Cargo.toml").read_text())
    features = manifest.get("features", {})
    if "conformance-internals" not in features:
        print("check_rust_features: the crate has no `conformance-internals` feature")
        return 1
    enabled = closure(features, features.get("default", []), set())
    leaked = {name for name in features if name.startswith("conformance") and name in enabled}
    if leaked:
        print(f"check_rust_features: default features of ish-harness include {sorted(leaked)}")
        return 1
    print("check_rust_features: the published crate's default features exclude conformance-internals")
    return 0


if __name__ == "__main__":
    sys.exit(main())
