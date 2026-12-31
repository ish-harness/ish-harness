#!/usr/bin/env python3
"""Prove SDK wrappers use Rust's answers, using the SDKs' own unit tests.

Conformance cases drive the cross-SDK runners, which often call the dispatcher directly and
do not assert on every response. The SDKs also ship unit tests that call the public wrappers.
This check closes what the case-based mutation sweep leaves open:

1. Split each SDK's tests into independently runnable units (pytest file, node test file,
   Go test function, JUnit class, the C# program, Rust test target) and run each once with the ABI trace on to
   learn which operations it reaches.
2. For every (SDK, operation) still listed in ``mutation_survivors.json``, rerun a unit that
   reaches the operation with ``ISH_ABI_MUTATE=<operation>``. The unit must fail: a unit that
   still passes did not depend on Rust's answer.
3. Pairs a unit kills are proven and are removed from the survivors file (``--update``);
   without ``--update`` they fail the check as stale entries (ratchet).

Chained mode, as CI runs it: ``check_wrapper_fault_injection.py TRACE --mutate --out cases.json`` writes the
pairs no conformance case could prove (survivors) and those no case could poison (vacuous);
``check_unit_test_mutation.py --from cases.json [--full]`` tries to prove them with unit tests and compares what
neither proves with the ledger. A survivor neither proves must be in the ledger with a reviewed reason; with --full,
ledger entries that are now proven must be removed (ratchet).

A unit proves a pair when it passed without the hook (the tracing run) and fails with it, not by a timeout, after
at least one call of the operation was really poisoned (the run did not write a ``~nochange`` row for every call).
A unit that passes while every call had nothing to poison or was an acknowledgement (``~ack``) is vacuous: it proves nothing and never clears a pair.
Pairs that stay vacuous are printed and written to ``mutation_vacuous.json`` next to the ``--from`` file
(``--vacuous-out FILE`` to choose), so a pair that is never really poisoned stays visible.

Usage: check_unit_test_mutation.py [--sdk go] [--limit N] [--seed N] [--update] [--from cases.json [--full]]
       [--vacuous-out FILE]
``--limit N`` takes N pairs per SDK, drawn with ``--seed`` (default: ``GITHUB_RUN_ID``, else random; printed).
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
import hooked_library  # noqa: E402
import operation_exercise  # noqa: E402
from sweep_common import HOST_SDKS, only_unchanged, only_unprovable, option, sample, seed  # noqa: E402

SURVIVORS = HERE / "mutation_survivors.json"
PY = ROOT / "sdks/python/.venv" / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
MAX_KILL_ATTEMPTS = 12
TIMED_OUT = 124


def units(sdk: str) -> list[tuple[str, list[str], Path]]:
    """(unit id, command, cwd) for every independently runnable test unit of an SDK."""
    if sdk == "python":
        py = str(PY) if PY.exists() else sys.executable
        files = sorted((ROOT / "sdks/python/tests").glob("test_*.py"))
        return [(f.name, [py, "-m", "pytest", str(f), "-q", "-x", "-p", "no:cacheprovider"], ROOT / "sdks/python")
                for f in files]
    if sdk == "typescript":
        files = sorted((ROOT / "sdks/typescript/test").glob("*.test.mjs"))
        return [(f.name, ["node", "--import", "./test/home.mjs", "--test", "--test-concurrency=1", f"test/{f.name}"], ROOT / "sdks/typescript")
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
    if sdk == "rust":
        # the crate's unit tests, then one unit per integration-test file of crates/ish-harness/tests
        files = sorted((ROOT / "crates/ish-harness/tests").glob("*.rs"))
        base = ["cargo", "test", "--locked", "-p", "ish-harness", "--features", f"ish-core/{hooked_library.FEATURE}",
                "--target-dir", str(hooked_library.TARGET_DIR)]
        return [("lib", [*base, "--lib"], ROOT),
                *((f.stem, [*base, "--test", f.stem], ROOT) for f in files)]
    raise SystemExit(f"unknown sdk {sdk}")


def run_unit(sdk: str, command: list[str], cwd: Path, extra: dict[str, str]) -> tuple[int, float, list[str], str]:
    """(exit code, seconds, operations sent to Rust, the tail of the unit's output)."""
    trace = Path(tempfile.gettempdir()) / f"ish-unit-mut-{uuid.uuid4().hex}.tsv"
    env = {**os.environ, "ANTHROPIC_BASE_URL": "", "ISH_NATIVE_LIBRARY": str(hooked_library.LIBRARY),
           "ISH_TEST_HOOK_LIBRARY": str(hooked_library.LIBRARY), "DOTNET_ROLL_FORWARD": "Major", "ISH_ABI_TRACE_FILE": str(trace), **extra}
    started = time.time()
    try:
        # Windows installs mvn as a .cmd file, which CreateProcess finds only by full path.
        command = [shutil.which(command[0]) or command[0], *command[1:]]
        done = subprocess.run(command, cwd=cwd, env=env, capture_output=True, text=True, timeout=600)
        code = done.returncode
        output = (done.stdout or "") + (done.stderr or "")
    except subprocess.TimeoutExpired:
        code, output = TIMED_OUT, "timed out after 600 s"
    rows = []
    if trace.exists():
        rows = [row[0] for row in operation_exercise.parse_trace(trace.read_text(errors="replace"))]
        trace.unlink()
    return code, time.time() - started, rows, "\n".join(output.splitlines()[-40:])


def warm_offline_cache(sdk: str, test_units: list) -> None:
    """Java's units run Maven offline (-o), and nothing before them need have run a test: the surefire plugin, its JUnit
    provider and JUnit may be missing from the Maven cache. Runs the first unit once online, which fetches them. A failure
    is only printed: the offline units that follow fail and are reported."""
    if sdk != "java" or not test_units:
        return
    unit_id, command, cwd = test_units[0]
    code, _seconds, _ops, output = run_unit(sdk, [arg for arg in command if arg != "-o"], cwd, {})
    if code != 0:
        print(f"{sdk}: the online run of {unit_id} that fills the cache failed; its output ends:\n{output}", flush=True)


def try_units(sdk: str, op: str, test_units: list, candidates: list) -> tuple[str, list[str]]:
    """Reruns the ``candidates`` units with ``op`` poisoned until one proves it: ("killed by <unit>", notes), else
    ("SURVIVED", ...) when a unit passed with a poisoned answer, ("vacuous", ...) when every unit that passed had
    nothing poisoned, or ("error", ...) when the units only failed for other reasons."""
    outcomes: list[str] = []
    notes: list[str] = []
    for _seconds, index in candidates:
        unit_id, command, cwd = test_units[index]
        code, _s, rows, output = run_unit(sdk, command, cwd, {"ISH_ABI_MUTATE": op})
        if code == 0:
            outcomes.append("vacuous" if only_unprovable(rows, op) else "SURVIVED")
        elif code == TIMED_OUT:
            outcomes.append("error")
            notes.append(f"{unit_id} timed out")
        elif only_unchanged(rows, op) or op not in rows:
            outcomes.append("error")
            notes.append(f"{unit_id} failed with nothing poisoned; its output ends:\n{output}")
        else:
            return f"killed by {unit_id}", notes
    for wanted in ("SURVIVED", "error", "vacuous"):
        if wanted in outcomes:
            return wanted, notes
    return "unreached", notes


def main(argv: list[str]) -> int:
    only = option(argv, "--sdk")
    limit = int(option(argv, "--limit") or 0) or None
    update = "--update" in argv
    data = json.loads(SURVIVORS.read_text())
    ledger = data["survivors"]
    source = option(argv, "--from")
    chained = source is not None
    case_vacuous: dict[str, dict[str, str]] = {}
    swept_by_cases: dict[str, set[str]] = {}
    if chained:
        swept = json.loads(Path(source).read_text())
        if not swept.get("swept"):
            print(f"Nothing to prove: {source} lists no swept pair; the case sweep reached nothing", file=sys.stderr)
            return 1
        survivors = {sdk: {op: {"case": case} for op, case in ops.items()} for sdk, ops in swept["survivors"].items()}
        case_vacuous = swept.get("vacuous", {})
        for sdk, op in swept["swept"]:
            swept_by_cases.setdefault(sdk, set()).add(op)
    else:
        survivors = ledger
    vacuous_out = option(argv, "--vacuous-out") or (str(Path(source).with_name("mutation_vacuous.json")) if chained else None)
    chosen_seed = seed(argv)
    if limit:
        print(f"Taking at most {limit} pairs per SDK, seed {chosen_seed} (repeat with --seed {chosen_seed})", flush=True)
    exposure = json.loads((HERE / "operation_exposure.json").read_text())
    # An SDK that never sends an operation itself (Rust does it for the SDK, or the SDK cannot host it)
    # has no wrapper whose result could be wrong.
    # PyO3 `covered:` entries are not exempt: those bindings carry their own mutation hook.
    exempt = {sdk: {op for op, why in rows.items()
                    if str(why).startswith("not_applicable:")
                    or (str(why).startswith("covered:") and "PyO3" not in str(why))}
              for sdk, rows in exposure.get("exceptions", {}).items()}
    hooked_library.build()  # the hooks are in no released library
    errors: list[str] = []
    never_poisoned: dict[str, dict[str, str]] = {}
    killed_total = 0
    for sdk in HOST_SDKS:
        if only and sdk != only:
            continue
        wanted = set(survivors.get(sdk, {})) | set(case_vacuous.get(sdk, {}))
        targets = sample([op for op in wanted if op not in exempt.get(sdk, set())], limit, chosen_seed)
        if not targets:
            continue
        test_units = units(sdk)
        warm_offline_cache(sdk, test_units)
        workers = 1 if sdk in ("java", "csharp", "rust") else 4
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
                if not op.startswith("~"):
                    reach.setdefault(op, []).append((seconds, index))
        if not reach:
            errors.append(f"{sdk}: no unit test sent Rust any operation; the ABI trace of the units is empty")
            continue
        killed: list[str] = []
        for op in targets:
            # A unit named for the operation (test_ops_mutation_native_sandbox_tools.py for sandbox.tools) is tried
            # first, then the fastest: an operation every unit reaches at import must not depend on timing order.
            slug = op.replace(".", "_")
            candidates = sorted(reach.get(op, []), key=lambda c: (slug not in test_units[c[1]][0], c))[:MAX_KILL_ATTEMPTS]
            if not candidates:
                print(f"unreached {sdk} {op}: no unit test sends it to Rust", flush=True)
                outcome, notes = "unreached", []
            else:
                outcome, notes = try_units(sdk, op, test_units, candidates)
                print(f"{outcome:>30}  {sdk} {op}", flush=True)
                for note in notes:
                    print(f"{'':>30}  {note}", flush=True)
            if outcome.startswith("killed"):
                killed.append(op)
            elif op in case_vacuous.get(sdk, {}) and op not in survivors.get(sdk, {}):
                # no case poisoned it and no unit proved it: listed, never counted as proven
                never_poisoned.setdefault(sdk, {})[op] = f"case {case_vacuous[sdk][op]} vacuous; unit tests: {outcome}"
            elif outcome == "vacuous":
                never_poisoned.setdefault(sdk, {})[op] = "every unit reaching it had nothing to poison"
        if chained:
            remaining = (set(survivors.get(sdk, {})) & set(targets)) - set(killed)
            for op in sorted(remaining):
                if op not in ledger.get(sdk, {}):
                    errors.append(f"{sdk}: '{op}' survives a poisoned Rust answer in every case and unit test; the SDK "
                                  "is not using Rust's result. Assert on it in a test, or review it into mutation_survivors.json")
            if "--full" in argv:
                # proven: a case killed it (swept, neither a case survivor nor vacuous) or a unit test did
                by_cases = swept_by_cases.get(sdk, set()) - set(survivors.get(sdk, {})) - set(case_vacuous.get(sdk, {}))
                proven = by_cases | set(killed)
                for op in sorted(ledger.get(sdk, {})):
                    if op in proven:
                        errors.append(f"{sdk}: '{op}' is now proven; remove it from mutation_survivors.json (ratchet)")
                    elif op not in swept_by_cases.get(sdk, set()):
                        errors.append(f"{sdk}: '{op}' is listed but no case reaches it (it was not swept); remove it (stale)")
            killed_total += len(killed)
            continue
        for op in killed:
            if update:
                survivors[sdk].pop(op, None)
            else:
                errors.append(f"{sdk}: '{op}' is proven by a unit test; remove it from mutation_survivors.json (ratchet)")
        killed_total += len(killed)
    if never_poisoned:
        print(f"{sum(map(len, never_poisoned.values()))} pairs no case or unit test poisons (vacuous):", flush=True)
        for sdk, ops in sorted(never_poisoned.items()):
            for op, why in sorted(ops.items()):
                print(f"  {sdk} {op}: {why}", flush=True)
    if vacuous_out:
        Path(vacuous_out).write_text(json.dumps(
            {"vacuous": {sdk: dict(sorted(ops.items())) for sdk, ops in sorted(never_poisoned.items())}}, indent=2) + "\n")
        print(f"Wrote {vacuous_out}", flush=True)
    if update and not chained and not errors:
        SURVIVORS.write_text(json.dumps(data, indent=2) + "\n")
        print(f"Updated {SURVIVORS.name}: {killed_total} pairs proven, "
              f"{sum(len(v) for v in survivors.values())} survivors remain")
        return 0
    if errors:
        if update and not chained:
            print(f"{SURVIVORS.name} is left as it was: a run that failed cannot tell which pairs are proven", file=sys.stderr)
        print("Unit-test mutation check failed:\n" + "\n".join(f"- {e}" for e in errors), file=sys.stderr)
        return 1
    print(f"Unit-test mutation check passed: {killed_total} pairs proven by unit tests, no regressions.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
