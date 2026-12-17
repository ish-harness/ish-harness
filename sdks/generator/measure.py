#!/usr/bin/env python3
"""Count non-blank, non-comment lines (the unit of sdks/conformance/sdk_size_budget.json).

  measure.py                    Go SDK line counts
"""

from __future__ import annotations

import importlib.util
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def count(paths, comments):
    total = 0
    for path in paths:
        for line in path.read_text(encoding="utf-8", errors="ignore").splitlines():
            s = line.strip()
            if s and not s.startswith(comments):
                total += 1
    return total


def files(base, *suffixes):
    return sorted(p for p in (ROOT / base).rglob("*") if p.is_file() and p.suffix in suffixes and "_test" not in p.name)


def main():
    spec = importlib.util.spec_from_file_location("budget", ROOT / "sdks/conformance/check_sdk_size_budget.py")
    budget = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(budget)
    go = ROOT / "sdks/go"
    rows = {
        "kernel (hand-written Go, shipping)": count(files("sdks/go/internal/kernel", ".go"), ("//",)),
        "generator templates + logic (hand-written Python)": count([ROOT / "sdks/generator/generate.py"], ("#",)),
        "generated internal/native/ Go": count(files("sdks/go/internal/native", ".go"), ("//",)),
        "generated native/ C (bridge.c + bridge.h)": count([go / "native/bridge.c", go / "native/bridge.h"], ("/*", "*", "//")),
        "generated ish/ Go: types_gen.go": count([go / "ish/types_gen.go"], ("//",)),
        "generated ish/ Go: ops_gen.go + ops_const_gen.go": count([go / "ish/ops_gen.go", go / "ish/ops_const_gen.go"], ("//",)),
        "generated ish/ Go: handles + callbacks + client + runtime + registry": count(
            [go / f"ish/{n}_gen.go" for n in ("handles", "callbacks", "client", "runtime", "registry")], ("//",)),
        "existing sdks/go hand-written (budget counting rules, .go only)": budget.count("go"),
        "existing sdks/go bridge.c + bridge.h (not in budget)": count([ROOT / "sdks/go/bridge.c", ROOT / "sdks/go/bridge.h"], ("/*", "*", "//")),
        "existing sdks/go budget": json.loads((ROOT / "sdks/conformance/sdk_size_budget.json").read_text())["budget"]["go"],
    }
    for k, v in rows.items():
        print(f"{v:>7}  {k}")


if __name__ == "__main__":
    main()
