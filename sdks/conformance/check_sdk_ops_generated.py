#!/usr/bin/env python3
"""Enforce that migrated SDKs reach Rust operations only through generated names.

For each hand-written SDK listed in MIGRATED (Python and TypeScript; Go, C# and Java are generated and are
checked through generated_sdks.verify() instead, see generated_sdks.py):

1. its generated operation table must match ``sdks/c/abi/operations.json``
   (``generate_sdk_ops.py --check``), and
2. no hand-written source file may contain a string literal equal to an ABI
   operation name; those must be generated constants instead.

Together these make the SDK's operation set exactly the Rust manifest, and make a
wrapper that invents, mistypes or hard-codes an operation fail CI.
"""

from __future__ import annotations

import json
import re
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import generated_sdks  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
MANIFEST = ROOT / "sdks/c/abi/operations.json"
GENERATOR = ROOT / "sdks/c/scripts/generate_sdk_ops.py"
EXCLUDED_PARTS = {"node_modules", "bin", "obj", "target", "dist", ".venv", "build", "cmd", "tests", "test"}

# sdk -> (source roots, suffixes, generated file, test suffix patterns)
MIGRATED = {
    "typescript": (("sdks/typescript/src",), (".ts",), "sdks/typescript/src/ops_gen.ts", ()),
    "python": (("sdks/python/src/ish",), (".py",), "sdks/python/src/ish/_ops_gen.py", ()),
}
LITERAL = re.compile(r"""(["'`])([a-z_0-9]+(?:\.[a-z_0-9]+)+)\1""")


def main() -> int:
    operations = set(json.loads(MANIFEST.read_text(encoding="utf-8"))["operations"])
    failures: list[str] = []
    generator = subprocess.run([sys.executable, str(GENERATOR), "--check"], capture_output=True, text=True)
    if generator.returncode != 0:
        failures.append(generator.stderr.strip() or "generated operation tables are stale")
    for sdk, (roots, suffixes, generated, test_suffixes) in MIGRATED.items():
        generated_path = ROOT / generated
        for rel in roots:
            for path in sorted((ROOT / rel).rglob("*")):
                if not path.is_file() or path.suffix not in suffixes or path == generated_path:
                    continue
                if EXCLUDED_PARTS & set(path.parts) or path.name.endswith(test_suffixes):
                    continue
                for number, line in enumerate(path.read_text(encoding="utf-8", errors="ignore").splitlines(), 1):
                    for match in LITERAL.finditer(line):
                        if match.group(2) in operations:
                            failures.append(
                                f"{sdk}: {path.relative_to(ROOT)}:{number} spells operation "
                                f"'{match.group(2)}'; use the generated constant"
                            )
    # Go, C# and Java are generated: the generator owns their operation tables and no hand-written source exists
    # outside the budgeted kernel, so the string-literal scan above is replaced by the generated-SDK gate.
    failures.extend(generated_sdks.verify())
    if failures:
        print("SDK operation generation check failed:", file=sys.stderr)
        print("\n".join(f"- {f}" for f in failures), file=sys.stderr)
        return 1
    print(f"SDK operation generation check passed for {', '.join(MIGRATED)}.")
    print(generated_sdks.SUMMARY)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
