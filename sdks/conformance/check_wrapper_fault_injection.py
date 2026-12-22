#!/usr/bin/env python3
"""Prove SDK results come from Rust by making Rust fail and watching the SDK.

For each (SDK, operation) that conformance reached, re-run the cases that reached it with
``ISH_ABI_FAULT_INJECT=<operation>`` so the Rust dispatcher returns an error for that operation, and
require at least one of them to fail. Cases are tried in a deterministic order that does not depend on
their names (smallest case first, then id) and the search stops at the first case
that detects the failure. If every reaching case still passes, the SDK produced the answer itself (a
local fallback or duplicated logic) or swallowed the failure, so the operation is listed as a survivor.

Survivors are compared with ``fault_injection_survivors.json``: a new survivor fails
the check, and a survivor that now dies must be removed from the file (ratchet).

Usage:
    check_wrapper_fault_injection.py TRACE.json [--sdk go] [--limit N] [--update] [--mutate]
``--mutate`` alters Rust's successful response (ISH_ABI_MUTATE) instead of failing it: a
case that still passes means the SDK did not use Rust's returned data.
where TRACE.json comes from ``ISH_OPERATION_TRACE_DUMP`` during a full run.
"""

from __future__ import annotations

import json
import os
import random
import sys
import tempfile
import uuid
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import run  # noqa: E402

MUTATE = "--mutate" in sys.argv
# --mutate poisons Rust's successful answer instead of failing it; the SDK result must change.
ENV_NAME = "ISH_ABI_MUTATE" if MUTATE else "ISH_ABI_FAULT_INJECT"
SURVIVORS = HERE / ("mutation_survivors.json" if MUTATE else "fault_injection_survivors.json")
HOST_SDKS = ("python", "typescript", "go", "csharp", "java")
# Operations whose failure a wrapper may legitimately ignore or that never carry a result.
HELPER_CASE = "portable_rust_helper_apis"
SKIP = {"handle.close", "handle.release", "abi.schema", "abi.validate", "persistence.flush", "not.a.real.operation"}


def prepare(case: dict) -> dict:
    case = json.loads(json.dumps(case))
    if case["kind"] in ("artifact_barrier", "artifact_barrier_complete"):
        case["artifact_path"] = str(Path(tempfile.gettempdir()) / f"ish-fi-artifact-{uuid.uuid4().hex}")
    if case.get("context_document") or case.get("temporary_directory"):
        case["storage_path"] = str(Path(tempfile.gettempdir()) / f"ish-fi-context-{uuid.uuid4().hex}")
    if case.get("context_offload") and case["context_offload"].get("offload_dir") == "temporary":
        case["context_offload"]["offload_dir"] = case["storage_path"]
    return case


def candidate_cases(trace: dict, cases: dict, sdk: str, op: str) -> list[str]:
    """Every case that reached ``op`` in ``sdk``, smallest case first (fewest operations traced), then case id."""
    found: list[tuple[int, str]] = []
    for key, rows in trace.items():
        case_id, case_sdk = key.split("|")
        if case_sdk != sdk or case_id not in cases:
            continue
        if any(name == op for name, _ in rows):
            # The helper-probe case calls every wrapper directly and is the only case reaching some operations;
            # it is tried after every ordinary case so it never hides one.
            found.append((case_id == HELPER_CASE, len(rows), case_id))
    return [case_id for _, _, case_id in sorted(found)]


def detect(candidates: list[str], attempt) -> tuple[str, str]:
    """Try ``candidates`` in order until one detects the injected change.

    ``attempt(case_id)`` returns "killed", "vacuous" or "survived". Returns ("killed", case) for the first
    case that detects it; otherwise ("survived", first surviving case), or ("vacuous", first case) when no
    case had anything to change. An operation no case detects is therefore still reported.
    """
    outcomes: dict[str, str] = {}
    for case_id in candidates:
        outcome = attempt(case_id)
        if outcome == "killed":
            return "killed", case_id
        outcomes[case_id] = outcome
    for case_id, outcome in outcomes.items():
        if outcome == "survived":
            return "survived", case_id
    return "vacuous", candidates[0]


def main(argv: list[str]) -> int:
    trace = json.loads(Path(argv[0]).read_text())
    only = argv[argv.index("--sdk") + 1] if "--sdk" in argv else None
    limit = int(argv[argv.index("--limit") + 1]) if "--limit" in argv else None
    cases = {c["id"]: c for c in json.loads((HERE / "cases.json").read_text())["cases"]}
    pairs: set[tuple[str, str]] = set()
    for key, rows in sorted(trace.items()):
        case_id, sdk = key.split("|")
        if sdk not in HOST_SDKS or (only and sdk != only) or case_id not in cases:
            continue
        for op in dict.fromkeys(op for op, _ in rows):
            if op not in SKIP:
                pairs.add((sdk, op))
    items = sorted(pairs)
    if limit:
        random.Random(7).shuffle(items)
        items = sorted(items[:limit])
    run.prepare_managed_runners(sorted({sdk for sdk, _ in items}))
    survivors: dict[str, dict[str, str]] = {}
    for sdk, op in items:
        def attempt(case_id: str) -> str:
            os.environ[ENV_NAME] = op
            try:
                run.run_one(sdk, prepare(cases[case_id]))
            except Exception:
                return "killed"
            finally:
                os.environ.pop(ENV_NAME, None)
            rows = run.TRACES.get((case_id, sdk), [])
            if MUTATE and any(name == f"~nochange:{op}" for name, _ in rows):
                return "vacuous"
            return "survived"

        status, case_id = detect(candidate_cases(trace, cases, sdk, op), attempt)
        if status == "killed":
            print(f"killed   {sdk} {op} ({case_id})", flush=True)
        elif status == "vacuous":
            print(f"vacuous  {sdk} {op} ({case_id}): Rust's answer has nothing to poison", flush=True)
        else:
            survivors.setdefault(sdk, {})[op] = case_id
            print(f"SURVIVED {sdk} {op} (no case detects it; first tried {case_id})", flush=True)
    if MUTATE and "--out" in argv:
        # Hand the case-based survivors to check_unit_test_mutation.py, which tries to prove them with
        # each SDK's own unit tests and compares what neither can prove with mutation_survivors.json.
        out = {"survivors": {sdk: dict(sorted(v.items())) for sdk, v in survivors.items()},
               "swept": sorted([sdk, op] for sdk, op in items)}
        Path(argv[argv.index("--out") + 1]).write_text(json.dumps(out, indent=2) + "\n")
        print(f"Wrote {len(items)} swept pairs, {sum(map(len, survivors.values()))} case survivors")
        return 0
    known = json.loads(SURVIVORS.read_text())["survivors"] if SURVIVORS.exists() else {}
    if "--update" in argv:
        merged = {sdk: {op: {"case": case, "reason": known.get(sdk, {}).get(op, {}).get("reason", "unreviewed")}
                        for op, case in sorted(v.items())} for sdk, v in survivors.items()}
        SURVIVORS.write_text(json.dumps({"schema_version": 1, "survivors": merged}, indent=2) + "\n")
        print(f"Wrote {SURVIVORS.name}: {sum(len(v) for v in merged.values())} survivors")
        return 0
    swept = set(items)
    errors = []
    for sdk, ops in known.items():
        for op, row in ops.items():
            if not str(row.get("reason", "")).strip() or row["reason"] == "unreviewed":
                errors.append(f"{sdk}: survivor '{op}' needs a reviewed reason in fault_injection_survivors.json")
    for sdk, ops in survivors.items():
        for op, case_id in ops.items():
            if op not in known.get(sdk, {}):
                errors.append(f"{sdk}: '{op}' survives a Rust failure in case {case_id}; the SDK is computing it locally")
    for sdk, ops in known.items():
        for op in ops:
            if not only and not limit and (sdk, op) not in swept:
                errors.append(f"{sdk}: '{op}' is listed as a survivor but no case reaches it (it was not swept); remove it (stale)")
            if (sdk, op) in swept and op not in survivors.get(sdk, {}):
                errors.append(f"{sdk}: '{op}' no longer survives; remove it from fault_injection_survivors.json (ratchet)")
    if errors:
        print("Fault-injection check failed:\n" + "\n".join(f"- {e}" for e in errors), file=sys.stderr)
        return 1
    print(f"Fault-injection check passed: {len(items)} SDK/operation pairs swept, {sum(map(len, survivors.values()))} known survivors.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
