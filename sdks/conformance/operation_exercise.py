"""Prove, from what Rust actually received, that conformance exercised every operation.

``run.py`` points ``ISH_ABI_TRACE_FILE`` at a temp file for every SDK/case run. The
Rust dispatcher appends ``operation<TAB>request JSON`` there, so the trace comes from
the core and cannot be faked by an SDK. This module turns those traces into

* ``operation-conformance.json``: which host SDKs reached each operation, and
* a gate: every ABI operation must be reached by every host SDK, be ``rust_internal``,
  or carry a reasoned ``untested`` exception in ``operation_exposure.json``. The
  exception list is a ratchet: an entry that is now exercised must be removed.
* a cross-SDK differential: for one case, every host SDK must send Rust the same
  multiset of requests for operations that are deterministic. A wrapper that adds,
  drops or rewrites input shows up here.
"""

from __future__ import annotations

import json
import re
from collections import Counter, defaultdict
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
MATRIX = HERE / "operation-conformance.json"
HOST_SDKS = ("python", "typescript", "go", "csharp", "java")


def parse_trace(text: str) -> list[tuple[str, str]]:
    rows = []
    for line in text.splitlines():
        if not line.strip():
            continue
        op, _, payload = line.partition("\t")
        rows.append((op, payload))
    return rows


UNIT_TEST_COMMANDS = {
    "python": (["uv", "run", "--directory", "sdks/python", "pytest", "tests", "-q", "-x"], {"ANTHROPIC_BASE_URL": ""}),
    "typescript": (["npm", "--prefix", "sdks/typescript", "test"], {}),
    "java": (["mvn", "-q", "-f", "sdks/java/pom.xml", "test"], {}),
    "csharp": (["dotnet", "run", "--project", "sdks/csharp/tests/Ish.Harness.Tests.csproj", "-c", "Release"], {"DOTNET_ROLL_FORWARD": "Major"}),
    "go": (["go", "test", "-count=1", "./..."], {}),
}


def collect_unit_test_ops(library: Path | str) -> dict[str, set[str]]:
    """Operations each SDK's own test suite sends to Rust, from the Rust-side trace.

    Conformance cases are cross-SDK; the SDKs also ship their own tests, which call
    many wrappers the cases do not. Running them with the dispatcher trace on counts
    those wrappers as exercised without any new cross-language case.
    """
    import os
    import shutil
    import subprocess
    import tempfile

    reached: dict[str, set[str]] = {}
    for sdk, (command, extra) in UNIT_TEST_COMMANDS.items():
        trace = Path(tempfile.gettempdir()) / f"ish-unit-trace-{sdk}-{os.getpid()}.tsv"
        trace.unlink(missing_ok=True)
        env = {**os.environ, **extra, "ISH_ABI_TRACE_FILE": str(trace),
               "ISH_NATIVE_LIBRARY": str(library)}
        cwd = ROOT / "sdks/go" if sdk == "go" else ROOT
        # Windows installs npm and mvn as .cmd files, which CreateProcess finds only by full path.
        command = [shutil.which(command[0]) or command[0], *command[1:]]
        completed = subprocess.run(command, cwd=cwd, env=env, capture_output=True, text=True)
        if completed.returncode != 0:
            raise RuntimeError(f"{sdk} unit tests failed while tracing operations:\n{completed.stdout[-1500:]}\n{completed.stderr[-1500:]}")
        reached[sdk] = {row[0] for row in parse_trace(trace.read_text(errors="replace"))} if trace.exists() else set()
        trace.unlink(missing_ok=True)
    return reached


def evaluate(traces: dict[tuple[str, str], list[tuple[str, str]]], write: bool = True,
             unit_test_ops: dict[str, set[str]] | None = None) -> list[str]:
    operations = json.loads((ROOT / "sdks/c/abi/operations.json").read_text())["operations"]
    exposure = json.loads((HERE / "operation_exposure.json").read_text())
    internal = set(exposure.get("rust_internal", {}))
    untested = exposure.get("untested", {})
    not_applicable = {
        sdk: {op for op, why in ops.items() if str(why).startswith("not_applicable:")}
        for sdk, ops in exposure.get("exceptions", {}).items()
    }
    reached: dict[str, set[str]] = defaultdict(set)
    for (_case, sdk), rows in traces.items():
        for op, _payload in rows:
            reached[sdk].add(op)
    for sdk, ops in (unit_test_ops or {}).items():
        reached[sdk] |= ops
    matrix = {op: sorted(sdk for sdk in HOST_SDKS if op in reached[sdk]) for op in operations}
    errors: list[str] = []
    for sdk in HOST_SDKS:
        entries = untested.get(sdk, {})
        for op in entries:
            errors.append(
                f"{sdk}: '{op}' is listed as untested; the ledger is closed. Every ABI operation must be "
                "reached dynamically, be rust_internal, or carry a not_applicable exception"
            )
        for op in operations:
            if op in internal or op in not_applicable.get(sdk, set()):
                continue
            exercised = op in reached[sdk]
            excepted = op in entries
            if not exercised and not excepted:
                errors.append(f"{sdk}: operation '{op}' was never reached by any conformance case; add a case "
                              f"or list it under untested.{sdk} with a reason")
            if exercised and excepted:
                errors.append(f"{sdk}: '{op}' is now exercised; remove it from untested.{sdk} (ratchet)")
        for op, reason in entries.items():
            if op not in operations:
                errors.append(f"untested.{sdk} lists unknown operation '{op}'")
            elif not str(reason).strip() or str(reason).strip() == "baseline":
                errors.append(f"untested.{sdk}['{op}'] needs a real reason")
    if write:
        MATRIX.write_text(json.dumps({"schema_version": 1, "operations": matrix}, indent=2) + "\n", encoding="utf-8")
    return errors


VOLATILE = re.compile(
    r"(/(?:var|tmp|private|Users|home)/[^\"]*|[A-Za-z]:\\\\[^\"]*"
    r"|\b[a-z]+_[0-9a-f]{6,}\b|\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b"
    r"|\b[0-9a-f]{16,}\b|\d{4}-\d{2}-\d{2}T[0-9:.]+Z?|\$BLOB:[0-9a-f]+)"
)


def shape(payload: str) -> str:
    """Request JSON with machine-specific values masked so SDKs can be compared."""
    return VOLATILE.sub("<v>", payload)


def top_keys(payload: str) -> tuple[str, ...]:
    try:
        value = json.loads(payload)
    except ValueError:
        return ("<non-json>",)
    return tuple(sorted(value)) if isinstance(value, dict) else ("<non-object>",)


def differential(traces: dict[tuple[str, str], list[tuple[str, str]]]) -> dict[str, dict[str, dict[str, list[str]]]]:
    """Per case and operation, request-key sets that differ between host SDKs.

    Every host SDK that reaches an operation in a case should hand Rust requests
    with the same top-level fields. A wrapper that injects a default, drops a
    field or renames one shows up as a key-set difference. Counts and values are
    not compared: SDKs legitimately batch or retry differently.
    """
    by_case: dict[str, dict[str, dict[str, set]]] = defaultdict(dict)
    for (case, sdk), rows in traces.items():
        if sdk not in HOST_SDKS:
            continue
        for op, payload in rows:
            by_case[case].setdefault(op, {}).setdefault(sdk, set()).add(top_keys(payload))
    diffs: dict[str, dict[str, dict[str, list[str]]]] = {}
    for case, ops in by_case.items():
        for op, per_sdk in ops.items():
            if len(per_sdk) < 2:
                continue
            union = set().union(*per_sdk.values())
            if all(keys == union for keys in per_sdk.values()):
                continue
            diffs.setdefault(case, {})[op] = {sdk: sorted({k for keys in sets for k in keys}) for sdk, sets in sorted(per_sdk.items())}
    return diffs
