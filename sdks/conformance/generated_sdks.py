#!/usr/bin/env python3
"""Shared evidence for the generated Go, C# and Java SDKs.

sdks/go, sdks/csharp and sdks/java are produced by sdks/generator from the Rust-owned specs; they contain no
hand-written behaviour except a budgeted kernel. The gates that were written for hand-written SDKs (wrapper-only,
source ownership, public API inventory, size budget, operation-name generation, README quickstarts, ...) therefore
retire for these languages and instead assert, through ``verify()``:

1. sdks/generator/check_generated.py passes (checked-in output equals generator output, a generated banner on every
   non-kernel source file, kernel line budgets, no operation name in a kernel), and
2. each SDK's generated operation table is exactly the Rust ABI manifest (no missing and no extra operation).

Gates call ``verify()`` and print ``SUMMARY`` so the retirement is visible in their output.
"""

from __future__ import annotations

import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
GENERATED_SDKS = ("go", "csharp", "java")
CHECK_GENERATED = ROOT / "sdks/generator/check_generated.py"
MANIFEST = ROOT / "sdks/c/abi/operations.json"
OP_TABLES = {
    "go": ROOT / "sdks/go/ish/ops_const_gen.go",
    "csharp": ROOT / "sdks/csharp/ish/OpNames.g.cs",
    "java": ROOT / "sdks/java/src/main/java/io/github/ishharness/OpNames.java",
}
OP_LITERAL = re.compile(r'"([a-z0-9_]+(?:\.[a-z0-9_]+)+)"')
SUMMARY = ("go, csharp and java are generated SDKs: every file is generated except the budgeted kernel, enforced by "
           "sdks/generator/check_generated.py (generated banner on every non-kernel file, kernel budget, no operation "
           "names in the kernel) and an operation table equal to the Rust manifest")


def verify() -> list[str]:
    """Return the problems that stop go/csharp/java from counting as covered (empty when covered)."""
    problems: list[str] = []
    completed = subprocess.run([sys.executable, str(CHECK_GENERATED)], cwd=ROOT, capture_output=True, text=True)
    if completed.returncode:
        problems.append("sdks/generator/check_generated.py failed:\n" + (completed.stdout + completed.stderr).strip())
    manifest = set(json.loads(MANIFEST.read_text(encoding="utf-8"))["operations"])
    for sdk, table in OP_TABLES.items():
        if not table.is_file():
            problems.append(f"{sdk}: generated operation table {table.relative_to(ROOT)} is missing")
            continue
        names = set(OP_LITERAL.findall(table.read_text(encoding="utf-8")))
        if names != manifest:
            problems.append(f"{sdk}: operation table differs from the Rust manifest "
                            f"(missing {sorted(manifest - names)[:5]}, extra {sorted(names - manifest)[:5]})")
    return problems


def main() -> int:
    problems = verify()
    if problems:
        print("\n".join(f"- {problem}" for problem in problems), file=sys.stderr)
        return 1
    print(SUMMARY)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
