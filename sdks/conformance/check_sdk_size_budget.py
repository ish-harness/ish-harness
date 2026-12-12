#!/usr/bin/env python3
"""Ratchet the amount of hand-written code each host SDK may contain.

Every behaviour is meant to live in Rust, so the code an SDK carries should only shrink. Every SDK is counted the same
way: its hand-written kernel (sdks/generator/check_generated.py, capped at KERNEL_CAP) plus its declared glue
(sdks/generator/glue.json, counted as sdks/generator/check_glue.py counts it), both by the one counting rule of
check_glue.py (non-blank lines that are not comments or documentation). The check fails when a count exceeds the
committed budget in ``sdk_size_budget.json``.

Raising a budget is a deliberate, reviewed change (CODEOWNERS covers the file); lowering it after a deletion is
encouraged. ``--update`` rewrites the file with the current counts, and only ever lowers a value unless
``--allow-increase`` is given.
"""

from __future__ import annotations

import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
BUDGET = Path(__file__).with_name("sdk_size_budget.json")
sys.path.insert(0, str(ROOT / "sdks/generator"))
from check_generated import KERNELS, kernel_lines  # noqa: E402
from check_glue import glue_lines  # noqa: E402

UNIT = "non-blank non-comment, non-documentation lines of hand-written SDK source"
NOTE = ("Every SDK is counted the same way: kernel lines (check_generated.py, one KERNEL_CAP for all) plus declared glue "
        "lines (glue.json, as check_glue.py counts them).")


def count(sdk: str) -> int:
    return kernel_lines(sdk) + glue_lines(sdk)


def main(argv: list[str]) -> int:
    current = {sdk: count(sdk) for sdk in KERNELS}
    budget = json.loads(BUDGET.read_text())["budget"] if BUDGET.exists() else {}
    if "--update" in argv:
        merged = {sdk: (current[sdk] if "--allow-increase" in argv or sdk not in budget else min(budget[sdk], current[sdk]))
                  for sdk in current}
        BUDGET.write_text(json.dumps({"schema_version": 2, "unit": UNIT, "budget": merged, "note": NOTE}, indent=2) + "\n")
        print(f"Wrote {BUDGET.name}: {merged}")
        return 0
    failures = []
    for sdk, lines in current.items():
        if sdk not in budget:
            failures.append(f"{sdk}: no budget recorded; run check_sdk_size_budget.py --update")
        elif lines > budget[sdk]:
            failures.append(f"{sdk}: {lines} hand-written lines exceed the budget of {budget[sdk]}; "
                            "move the behaviour into Rust, or raise the budget in a reviewed change")
    if failures:
        print("SDK size budget check failed:", file=sys.stderr)
        print("\n".join(f"- {f}" for f in failures), file=sys.stderr)
        return 1
    print("SDK size budget check passed (kernel + glue): " + ", ".join(f"{s} {n}/{budget[s]}" for s, n in current.items()))
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
