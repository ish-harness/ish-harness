#!/usr/bin/env python3
"""Static gate over the conformance suite itself: the suite must be able to prove the six SDKs identical.

run.py proves behaviour dynamically (every case in every SDK, Rust's own trace of what each SDK sent). This gate proves
the suite is not hollow, from the committed files, so it can run before (and without) the long dynamic run:

  1. scope        every case runs in all six SDKs (python, typescript, go, csharp, java, rust); `sdks` may never drop one
                  and a case may not run in Rust alone;
  2. error codes  every code of crates/ish-core/schemas/error-codes.json is asserted by a case (a `code` / `*_code`
                  value inside a case's `expected`), so a message or class that drifts in one SDK fails somewhere;
  3. capabilities a feature family is `covered` only if it names cases, and every case it names exists;
  4. operations   operation_exposure.json carries no `untested` or per-SDK exception entries, and the committed
                  operation-conformance.json shows every non-internal operation reached by all six SDKs;
  5. requests     operation-differential.json is empty: for every case and operation all SDKs sent Rust the same
                  requests (run.py enforces this on every run);
  6. workflows    ci.yml, release-all.yml and parity.yml run `run.py --sdk all --require-complete
                  --require-surface-complete`, and release-all.yml runs it before any publish job can start.
  7. inventory    public-api-surface.json inventories the public surface of all six SDKs (Go, C#, Java and Rust included), not
                  just Python and TypeScript, and the inventory is current with the API locks;

There is no allowlist. Usage: check_conformance_coverage.py [--root DIR]
"""

from __future__ import annotations

import hashlib
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
HOSTS = ("python", "typescript", "go", "csharp", "java", "rust")  # Rust is the sixth SDK (crate ish-harness)
RUN_COMMAND = re.compile(r"sdks/conformance/run\.py\s+--sdk\s+all\b(?=[^\n]*--require-complete)(?=[^\n]*--require-surface-complete)")


def code_values(node, out: set, key: str = "") -> None:
    """Every string a `code` / `*_code` / `*_codes` key holds anywhere inside `node`."""
    if isinstance(node, dict):
        for k, v in node.items():
            code_values(v, out, k)
    elif isinstance(node, list):
        for v in node:
            code_values(v, out, key)
    elif isinstance(node, str) and re.search(r"(^|_)codes?$", key):
        out.add(node)


def check(root: Path = ROOT) -> list[str]:
    conf = root / "sdks/conformance"
    problems: list[str] = []
    cases = json.loads((conf / "cases.json").read_text(encoding="utf-8"))["cases"]
    ids = [c["id"] for c in cases]
    if len(ids) != len(set(ids)):
        problems.append("cases.json has duplicate case ids")

    for case in cases:  # 1
        scope = case.get("sdks")
        if scope is not None and not set(HOSTS) <= set(scope):
            problems.append(f"case {case['id']} skips {sorted(set(HOSTS) - set(scope))} (runs in {sorted(scope)}); every case runs in all six SDKs")

    codes = json.loads((root / "crates/ish-core/schemas/error-codes.json").read_text(encoding="utf-8"))["codes"]  # 2
    asserted: set = set()
    for case in cases:
        code_values(case.get("expected", {}), asserted)
    for code in sorted(set(codes) - asserted):
        problems.append(f"error code '{code}' is not asserted by any case (no `code` value in a case's expected)")

    caps = json.loads((conf / "capabilities.json").read_text(encoding="utf-8"))  # 3
    known = set(ids)
    for family in caps["feature_inventory"]:
        named = family.get("cases") or []
        if family.get("differential_status") == "covered" and not named:
            problems.append(f"feature family '{family['id']}' is 'covered' but names no cases")
        for cid in named:
            if cid not in known:
                problems.append(f"feature family '{family['id']}' names unknown case '{cid}'")

    exposure = json.loads((conf / "operation_exposure.json").read_text(encoding="utf-8"))  # 4
    for sdk, entries in exposure.get("untested", {}).items():
        for op in entries:
            problems.append(f"operation_exposure untested.{sdk} lists '{op}'")
    for sdk, entries in exposure.get("exceptions", {}).items():
        for op in entries:
            problems.append(f"operation_exposure exceptions.{sdk} lists '{op}'")
    internal = set(exposure.get("rust_internal", {}))
    matrix = json.loads((conf / "operation-conformance.json").read_text(encoding="utf-8"))["operations"]
    for op, sdks in sorted(matrix.items()):
        if op not in internal and set(sdks) != set(HOSTS):
            problems.append(f"operation '{op}' is reached only by {sorted(sdks) or 'no SDK'} in conformance (needs all six)")

    differential = json.loads((conf / "operation-differential.json").read_text(encoding="utf-8"))  # 5
    for case, ops in sorted(differential.items()):
        for op in sorted(ops):
            problems.append(f"operation-differential.json: SDKs sent different requests for {case}/{op}")

    surface = json.loads((conf / "public-api-surface.json").read_text(encoding="utf-8"))  # 7
    locks = surface.get("sdk_locks", {})
    for sdk in HOSTS:
        entry = locks.get(sdk)
        lock = root / "sdks/generator/api" / f"{sdk}.txt"
        if not entry or not entry.get("declarations"):
            problems.append(f"public-api-surface.json does not inventory {sdk}; every SDK is inventoried (run public_api_inventory.py)")
            continue
        text = lock.read_text(encoding="utf-8")
        if hashlib.sha256(text.encode("utf-8")).hexdigest() != entry.get("sha256"):
            problems.append(f"public-api-surface.json inventories a stale {sdk} surface; run public_api_inventory.py")

    wf = root / ".github/workflows"  # 6
    action = (root / ".github/actions/sdk-conformance/action.yml").read_text(encoding="utf-8")
    if not RUN_COMMAND.search(action):
        problems.append("the sdk-conformance action does not run `run.py --sdk all --require-complete --require-surface-complete`")
    for name in ("ci.yml", "release-all.yml", "parity.yml"):
        text = (wf / name).read_text(encoding="utf-8")
        if name == "parity.yml":
            if not RUN_COMMAND.search(text):
                problems.append("parity.yml does not run `run.py --sdk all --require-complete --require-surface-complete`")
        elif "uses: ./.github/actions/sdk-conformance" not in text:
            problems.append(f"{name} does not use the sdk-conformance action")
    release = (wf / "release-all.yml").read_text(encoding="utf-8")
    approve = re.search(r"\n  approve:\n(?:    .*\n)+", release)
    needs = re.search(r"needs:\s*(\[[^\]]*\]|\S+)", approve.group(0)) if approve else None
    if not needs or "conformance" not in needs.group(1):
        problems.append("release-all.yml: the `approve` job (which every publish job needs) does not need the `conformance` job")
    for m in re.finditer(r"\n  (publish-[a-z-]+):\n((?:    .*\n|\n)+?)(?=\n  [a-z]|\Z)", release):
        n = re.search(r"needs:\s*(\[[^\]]*\]|\S+)", m.group(2))
        if not n or not ("approve" in n.group(1) or "inspect-npm" in n.group(1)):
            problems.append(f"release-all.yml: {m.group(1)} does not wait for approval (and so for conformance)")
    return problems


def main(argv: list[str]) -> int:
    root = Path(argv[argv.index("--root") + 1]) if "--root" in argv else ROOT
    problems = check(root)
    if problems:
        print(f"Conformance coverage check failed: {len(problems)} problems", file=sys.stderr)
        for p in problems[:60]:
            print(f"- {p}", file=sys.stderr)
        if len(problems) > 60:
            print(f"- ... and {len(problems) - 60} more", file=sys.stderr)
        return 1
    print("Conformance coverage check passed.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
