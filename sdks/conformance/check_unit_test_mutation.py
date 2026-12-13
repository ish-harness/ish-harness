#!/usr/bin/env python3
"""Prove SDK wrappers use Rust's answers, using the SDKs' own unit tests.

Conformance cases drive the cross-SDK runners, which often call the dispatcher directly and
do not assert on every response. The SDKs also ship unit tests that call the public wrappers.
This check closes what the case-based mutation sweep leaves open:

1. Split each SDK's tests into independently runnable units (pytest file, node test file,
   Go test function, JUnit class, the C# program) and run each once with the ABI trace on to
   learn which operations it reaches.
2. For every (SDK, operation) still listed in ``mutation_survivors.json``, rerun a unit that
   reaches the operation with ``ISH_ABI_MUTATE=<operation>``. The unit must fail: a unit that
   still passes did not depend on Rust's answer.
3. Pairs a unit kills are proven and are removed from the survivors file (``--update``);
   without ``--update`` they fail the check as stale entries (ratchet).

Chained mode, as CI runs it: ``check_wrapper_fault_injection.py TRACE --mutate --out cases.json`` writes the
pairs no conformance case could prove; ``check_unit_test_mutation.py --from cases.json [--full]`` tries to prove
them with unit tests and compares what neither proves with the ledger. A pair neither proves must be in the ledger
with a reviewed reason; with --full, ledger entries that are now proven must be removed (ratchet).

Usage: check_unit_test_mutation.py [--sdk go] [--limit N] [--update] [--from cases.json [--full]]
"""

from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import uuid
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(HERE))
import operation_exercise  # noqa: E402

SURVIVORS = HERE / "mutation_survivors.json"
LIB = ROOT / "target/release" / (
    "ish_core.dll" if os.name == "nt" else "libish_core.dylib" if sys.platform == "darwin" else "libish_core.so")
PY = ROOT / "sdks/python/.venv" / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
MAX_KILL_ATTEMPTS = 12


def units(sdk: str) -> list[tuple[str, list[str], Path]]:
    """(unit id, command, cwd) for every independently runnable test unit of an SDK."""
    if sdk == "python":
        py = str(PY) if PY.exists() else sys.executable
        files = sorted((ROOT / "sdks/python/tests").glob("test_*.py"))
        return [(f.name, [py, "-m", "pytest", str(f), "-q", "-x", "-p", "no:cacheprovider"], ROOT / "sdks/python")
                for f in files]
    if sdk == "typescript":
        files = sorted((ROOT / "sdks/typescript/test").glob("*.test.mjs"))
        return [(f.name, ["node", "--test", "--test-concurrency=1", f"test/{f.name}"], ROOT / "sdks/typescript")
                for f in files]
    if sdk == "go":
        listing = subprocess.run(["go", "test", "-list", ".", "./tests/"], cwd=ROOT / "sdks/go",
                                 capture_output=True, text=True).stdout
        names = [line for line in listing.splitlines() if re.fullmatch(r"Test\w+", line)]
        return [(name, ["go", "test", "-count=1", "-run", f"^{name}$", "./tests/"], ROOT / "sdks/go") for name in names]
    if sdk == "java":
        classes = sorted(p.stem for p in (ROOT / "sdks/java/src/test/java/io/github/ishharness").glob("*Test.java"))
        return [(name, ["mvn", "-o", "-q", "-f", "sdks/java/pom.xml", f"-Dtest={name}", "test"], ROOT)
                for name in classes]
    if sdk == "csharp":
        # tests/Program.cs runs every [Test] whose "Class.Method" name contains its argument; one unit per test class
        classes = sorted({m for f in (ROOT / "sdks/csharp/tests").glob("*Tests.cs")
                          for m in re.findall(r"public static class (\w+Tests)\b", f.read_text(encoding="utf-8"))})
        return [(name, ["dotnet", "run", "--project", "sdks/csharp/tests/Ish.Harness.Tests.csproj", "-c", "Release",
                        "--", f"{name}."], ROOT) for name in classes]
    raise SystemExit(f"unknown sdk {sdk}")


def run_unit(sdk: str, command: list[str], cwd: Path, extra: dict[str, str]) -> tuple[int, float, list[str], str]:
    """(exit code, seconds, operations sent to Rust, the tail of the unit's output)."""
    trace = Path(tempfile.gettempdir()) / f"ish-unit-mut-{uuid.uuid4().hex}.tsv"
    env = {**os.environ, "ANTHROPIC_BASE_URL": "", "ISH_NATIVE_LIBRARY": str(LIB),
           "DOTNET_ROLL_FORWARD": "Major", "ISH_ABI_TRACE_FILE": str(trace), **extra}
    started = time.time()
    try:
        # Windows installs mvn as a .cmd file, which CreateProcess finds only by full path.
        command = [shutil.which(command[0]) or command[0], *command[1:]]
        done = subprocess.run(command, cwd=cwd, env=env, capture_output=True, text=True, timeout=600)
        code = done.returncode
        output = (done.stdout or "") + (done.stderr or "")
    except subprocess.TimeoutExpired:
        code, output = 124, "timed out after 600 s"
    rows = []
    if trace.exists():
        rows = [row[0] for row in operation_exercise.parse_trace(trace.read_text(errors="replace"))]
        trace.unlink()
    return code, time.time() - started, rows, "\n".join(output.splitlines()[-40:])


def main(argv: list[str]) -> int:
    only = argv[argv.index("--sdk") + 1] if "--sdk" in argv else None
    limit = int(argv[argv.index("--limit") + 1]) if "--limit" in argv else None
    update = "--update" in argv
    data = json.loads(SURVIVORS.read_text())
    ledger = data["survivors"]
    chained = "--from" in argv
    if chained:
        swept = json.loads(Path(argv[argv.index("--from") + 1]).read_text())
        survivors = {sdk: {op: {"case": case} for op, case in ops.items()} for sdk, ops in swept["survivors"].items()}
    else:
        survivors = ledger
    exposure = json.loads((HERE / "operation_exposure.json").read_text())
    # An SDK that never sends an operation itself (Rust does it for the SDK, or the SDK cannot host it)
    # has no wrapper whose result could be wrong.
    # PyO3 `covered:` entries are not exempt: those bindings carry their own mutation hook.
    exempt = {sdk: {op for op, why in rows.items()
                    if str(why).startswith("not_applicable:")
                    or (str(why).startswith("covered:") and "PyO3" not in str(why))}
              for sdk, rows in exposure.get("exceptions", {}).items()}
    errors: list[str] = []
    killed_total = 0
    for sdk in ("python", "typescript", "go", "java", "csharp"):
        if only and sdk != only:
            continue
        targets = sorted(op for op in survivors.get(sdk, {}) if op not in exempt.get(sdk, set()))
        if limit:
            targets = targets[:limit]
        if not targets:
            continue
        test_units = units(sdk)
        workers = 1 if sdk in ("java", "csharp") else 4
        print(f"[{sdk}] tracing {len(test_units)} test units", flush=True)
        with ThreadPoolExecutor(workers) as pool:
            baseline = list(pool.map(lambda u: run_unit(sdk, u[1], u[2], {}), test_units))
        reach: dict[str, list[tuple[float, int]]] = {}
        for index, (code, seconds, ops, output) in enumerate(baseline):
            if code != 0:
                errors.append(f"{sdk}: unit {test_units[index][0]} fails without mutation")
                print(f"{sdk}: unit {test_units[index][0]} fails without mutation; its output ends:\n{output}", flush=True)
                continue
            for op in set(ops):
                reach.setdefault(op, []).append((seconds, index))
        killed: list[str] = []
        for op in targets:
            # A unit named for the operation (test_ops_mutation_native_sandbox_tools.py for sandbox.tools) is tried
            # first, then the fastest: an operation every unit reaches at import must not depend on timing order.
            slug = op.replace(".", "_")
            candidates = sorted(reach.get(op, []), key=lambda c: (slug not in test_units[c[1]][0], c))[:MAX_KILL_ATTEMPTS]
            if not candidates:
                print(f"unreached {sdk} {op}: no unit test sends it to Rust", flush=True)
                continue
            outcome = "SURVIVED"
            for _seconds, index in candidates:
                unit_id, command, cwd = test_units[index]
                code, _s, rows, _out = run_unit(sdk, command, cwd, {"ISH_ABI_MUTATE": op})
                if code != 0:
                    outcome = f"killed by {unit_id}"
                    break
                if f"~nochange:{op}" in rows:
                    outcome = "vacuous"
                    break
            print(f"{outcome:>30}  {sdk} {op}", flush=True)
            if outcome.startswith("killed") or outcome == "vacuous":
                killed.append(op)
        if chained:
            remaining = set(targets) - set(killed)
            for op in sorted(remaining):
                if op not in ledger.get(sdk, {}):
                    errors.append(f"{sdk}: '{op}' survives a poisoned Rust answer in every case and unit test; the SDK "
                                  "is not using Rust's result. Assert on it in a test, or review it into mutation_survivors.json")
            if "--full" in argv:
                for op in sorted(set(ledger.get(sdk, {})) - remaining):
                    errors.append(f"{sdk}: '{op}' is now proven; remove it from mutation_survivors.json (ratchet)")
            killed_total += len(killed)
            continue
        for op in killed:
            if update:
                survivors[sdk].pop(op, None)
            else:
                errors.append(f"{sdk}: '{op}' is proven by a unit test; remove it from mutation_survivors.json (ratchet)")
        killed_total += len(killed)
    if update and not chained:
        SURVIVORS.write_text(json.dumps(data, indent=2) + "\n")
        print(f"Updated {SURVIVORS.name}: {killed_total} pairs proven, "
              f"{sum(len(v) for v in survivors.values())} survivors remain")
        return 0
    if errors:
        print("Unit-test mutation check failed:\n" + "\n".join(f"- {e}" for e in errors), file=sys.stderr)
        return 1
    print(f"Unit-test mutation check passed: {killed_total} stale entries, no regressions.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
