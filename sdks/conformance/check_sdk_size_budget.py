#!/usr/bin/env python3
"""Cap and ratchet the amount of hand-written code each host SDK may contain.

Every behaviour lives in Rust. The hard cap is HAND_WRITTEN_CAP (sdks/generator/check_generated.py, the same for every
SDK, 0 counted lines); the budget file can only sit at or below it and ratchets down. Every SDK is counted the same
way: its hand-written kernel plus its declared glue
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
import generate  # noqa: E402
from check_generated import HAND_WRITTEN_CAP, KERNEL_FILES, KERNELS, hand_written, render_all  # noqa: E402
from check_glue import code_lines  # noqa: E402

UNIT = "non-blank non-comment, non-documentation lines of hand-written SDK source"
NOTE = ("Every SDK is counted the same way: kernel lines (check_generated.py, one KERNEL_CAP for all) plus declared glue "
        "lines (glue.json, as check_glue.py counts them).")


def measure() -> dict[str, dict]:
    """What each SDK's count is a count OF, derived from the generator's own output list (never from a list of names kept here).

    scanned     the SDK source files under the target's SOURCE_ROOT (the files `generate.py --check` holds to "written by the generator")
    generated   how many of them the generator writes
    kernel      the generated kernel files (check_generated.KERNEL_FILES: native loader, FFI binding, runtime) and their counted lines
    lines       the hand-written counted lines: scanned files the generator does not write, plus declared glue (0 for every SDK)
    A count of 0 is only a result when `scanned` is positive and the kernel files exist among the generated ones: an empty scan or a kernel
    path that no longer matches (a renamed kernel) would make the budget measure nothing, and fails below instead of passing silently.
    """
    out = {}
    for sdk, (target, files) in render_all().items():
        root = target.SOURCE_ROOT
        written = {(target.OUT / rel).resolve() for rel in files}
        scanned = [p for p in sorted(root.rglob("*")) if p.is_file() and p.suffix in generate.SOURCE_SUFFIXES
                   and not generate.NOT_SDK_SOURCE & set(p.relative_to(root).parts[:-1])]
        kernel = [k for k in sorted(ROOT.glob(KERNEL_FILES[sdk])) if k.resolve() in written]
        out[sdk] = {"scanned": len(scanned), "generated": sum(p.resolve() in written for p in scanned), "kernel_files": len(kernel),
                    "kernel_lines": sum(len(code_lines(k, sdk)) if sdk != "rust" else len([ln for ln in k.read_text(encoding="utf-8").splitlines()
                                                                                              if ln.strip() and not ln.strip().startswith("//")]) for k in kernel),
                    "lines": hand_written(sdk, target, files)[1]}
    return out


def count(sdk: str) -> int:
    return measure()[sdk]["lines"]


def main(argv: list[str]) -> int:
    measured = measure()
    current = {sdk: measured[sdk]["lines"] for sdk in (*KERNELS, "rust")}
    budget = json.loads(BUDGET.read_text())["budget"] if BUDGET.exists() else {}
    if "--update" in argv:
        merged = {sdk: min(HAND_WRITTEN_CAP, current[sdk] if sdk not in budget else min(budget[sdk], current[sdk]))
                  for sdk in current}
        BUDGET.write_text(json.dumps({"schema_version": 2, "unit": UNIT, "budget": merged, "note": NOTE}, indent=2) + "\n")
        print(f"Wrote {BUDGET.name}: {merged}")
        return 0
    failures = []
    for sdk, m in measured.items():
        if m["scanned"] == 0 or m["generated"] == 0:
            failures.append(f"{sdk}: the scan found {m['scanned']} source files ({m['generated']} generated): the budget measures nothing")
        if m["kernel_files"] == 0:
            failures.append(f"{sdk}: check_generated.KERNEL_FILES[{sdk!r}] matches no file the generator writes: the kernel is not measured")
    for sdk, lines in current.items():
        if lines > HAND_WRITTEN_CAP:
            failures.append(f"{sdk}: {lines} hand-written lines exceed the hard cap of {HAND_WRITTEN_CAP} "
                            "(check_generated.py HAND_WRITTEN_CAP); a budget cannot raise it")
        if sdk in budget and budget[sdk] > HAND_WRITTEN_CAP:
            failures.append(f"{sdk}: the recorded budget {budget[sdk]} is above the hard cap {HAND_WRITTEN_CAP}")
        if sdk not in budget:
            failures.append(f"{sdk}: no budget recorded; run check_sdk_size_budget.py --update")
        elif lines > budget[sdk]:
            failures.append(f"{sdk}: {lines} hand-written lines exceed the budget of {budget[sdk]}; "
                            "move the behaviour into Rust, or raise the budget in a reviewed change")
    if failures:
        print("SDK size budget check failed:", file=sys.stderr)
        print("\n".join(f"- {f}" for f in failures), file=sys.stderr)
        return 1
    print("SDK size budget check passed (hand-written kernel + glue lines / budget): " + ", ".join(f"{s} {n}/{budget[s]}" for s, n in current.items()))
    for sdk, m in measured.items():
        print(f"  {sdk}: {m['scanned']} source files scanned, {m['generated']} written by the generator, {m['kernel_files']} kernel files "
              f"({m['kernel_lines']} generated kernel lines), {m['lines']} hand-written lines")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
