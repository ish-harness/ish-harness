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
    check_wrapper_fault_injection.py TRACE.json [--sdk go] [--limit N] [--seed N] [--update] [--mutate [--out FILE]]
where TRACE.json comes from ``ISH_OPERATION_TRACE_DUMP`` during a full run.

``--mutate`` alters Rust's successful response (ISH_ABI_MUTATE) instead of failing it: a
case that still passes means the SDK did not use Rust's returned data. A case whose every call of the
operation had nothing to poison or was an acknowledgement (each wrote a ``~nochange`` or ``~ack`` row) proves
nothing by passing: the pair is
vacuous, listed apart and written to ``--out`` so a pair that is never really poisoned stays visible.

The hooks are in no released library: the sweep first builds ish-core with them (``hooked_library.py``).

``--limit N`` sweeps N pairs drawn with ``--seed`` (default: ``GITHUB_RUN_ID``, else random); the seed is
printed so a run can be repeated. A sweep that reaches no pair fails.

A case counts as detecting the change only for the right reason. Fault injection: its failure names the
injected fault (Rust's message ``fault injected into operation '<op>' by ISH_ABI_FAULT_INJECT``).
Mutation: at least one call of the operation was poisoned, and the failure shows a poisoned value
(``~MUTATED``) or the case passes again when rerun without the hook. A timeout or any other failure is an
error, not a detection, and fails the check.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import uuid
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import run  # noqa: E402
from sweep_common import FAULT_MESSAGE, HOST_SDKS, POISON_MARK, only_unchanged, only_unprovable, option, sample, seed  # noqa: E402

CASES = HERE / "cases.json"
FAULT_SURVIVORS = HERE / "fault_injection_survivors.json"
MUTATION_SURVIVORS = HERE / "mutation_survivors.json"
HELPER_CASE = "portable_rust_helper_apis"
# Operations not swept, each with the reason a wrapper may ignore its failure or its answer.
SKIP = {
    # runners close handles in cleanup, where a failure is ignored; handle counts are compared strictly elsewhere
    "handle.close",
    # a finalizer releases a handle the program dropped and never raises
    "handle.release",
}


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
    found: list[tuple[bool, int, str]] = []
    for key, rows in trace.items():
        case_id, case_sdk = key.split("|")
        if case_sdk != sdk or case_id not in cases:
            continue
        if any(name == op for name, _ in rows):
            # The helper-probe case calls every wrapper directly and is the only case reaching some operations;
            # it is tried after every ordinary case so it never hides one.
            found.append((case_id == HELPER_CASE, len(rows), case_id))
    return [case_id for _, _, case_id in sorted(found)]


def swept_pairs(trace: dict, cases: dict, only: str | None) -> list[tuple[str, str]]:
    """Every (SDK, operation) a host SDK sent Rust in a known case, less SKIP."""
    pairs: set[tuple[str, str]] = set()
    for key, rows in trace.items():
        case_id, sdk = key.split("|")
        if sdk not in HOST_SDKS or (only and sdk != only) or case_id not in cases:
            continue
        for op, _ in rows:
            # `~nochange:<op>` rows (and any other `~` row) are notes of the trace, not calls
            if not op.startswith("~") and op not in SKIP:
                pairs.add((sdk, op))
    return sorted(pairs)


def detect(candidates: list[str], attempt) -> tuple[str, str]:
    """Try ``candidates`` in order until one detects the injected change.

    ``attempt(case_id)`` returns "killed", "survived", "error" or "vacuous". Returns ("killed", case) for the
    first case that detects it; otherwise ("survived", first surviving case), else ("error", first case that
    failed for another reason), else ("vacuous", first case) when no case had anything to change. An operation
    no case detects is therefore still reported.
    """
    outcomes: dict[str, str] = {}
    for case_id in candidates:
        outcome = attempt(case_id)
        if outcome == "killed":
            return "killed", case_id
        outcomes[case_id] = outcome
    for wanted in ("survived", "error"):
        for case_id, outcome in outcomes.items():
            if outcome == wanted:
                return wanted, case_id
    return "vacuous", candidates[0]


RUNNER_OUTPUT: list[str] = []


def keep_runner_output(tool_run):
    """Wraps ``run._tool_run`` so the output of each runner process ``run.run_one`` starts is kept: a case that fails
    on a result comparison names only the difference, while the runner's own output holds the SDK's error."""
    def wrapped(args, *rest, **kwargs):
        done = tool_run(args, *rest, **kwargs)
        if kwargs.get("capture_output"):
            RUNNER_OUTPUT.append(f"{done.stdout or ''}\n{done.stderr or ''}")
        return done
    wrapped.keeps_output = True
    return wrapped


def run_case(sdk: str, case: dict, env: dict[str, str]) -> tuple[BaseException | None, str, list[str]]:
    """Runs one case with ``env`` set: (the failure or None, the failure text with the runner's output, the
    operation names of the case's trace)."""
    RUNNER_OUTPUT.clear()
    run.TRACES.pop((case["id"], sdk), None)
    os.environ.update(env)
    failure: BaseException | None = None
    try:
        run.run_one(sdk, prepare(case))
    except Exception as error:  # noqa: BLE001 - any failure of the case is read below
        failure = error
    finally:
        for name in env:
            os.environ.pop(name, None)
    names = [name for name, _ in run.TRACES.get((case["id"], sdk), [])]
    return failure, f"{failure}\n" + "\n".join(RUNNER_OUTPUT), names


def first_lines(text: str, count: int = 6) -> str:
    return " | ".join(line.strip() for line in text.strip().splitlines()[:count] if line.strip())


def attempt_fault(sdk: str, op: str, case: dict, details: dict[str, str]) -> str:
    failure, text, _names = run_case(sdk, case, {"ISH_ABI_FAULT_INJECT": op})
    if failure is None:
        return "survived"
    if FAULT_MESSAGE.format(op=op) in text:
        return "killed"
    if isinstance(failure, subprocess.TimeoutExpired):
        details[case["id"]] = f"timed out: {failure}"
    else:
        details[case["id"]] = f"failed without naming the injected fault: {first_lines(text)}"
    return "error"


def attempt_mutation(sdk: str, op: str, case: dict, details: dict[str, str]) -> str:
    failure, text, names = run_case(sdk, case, {"ISH_ABI_MUTATE": op})
    if failure is None:
        # over unchanged answers and acknowledgements alone, a pass proves nothing
        return "vacuous" if only_unprovable(names, op) else "survived"
    if only_unchanged(names, op):
        # no call of the operation had data to poison: the failure has another cause
        details[case["id"]] = f"failed with nothing poisoned: {first_lines(text)}"
        return "error"
    if isinstance(failure, subprocess.TimeoutExpired):
        details[case["id"]] = f"timed out: {failure}"
        return "error"
    if POISON_MARK in text:
        return "killed"
    # A poisoned number or flag leaves no mark: the case must pass again without the hook.
    control, control_text, _ = run_case(sdk, case, {})
    if control is None:
        return "killed"
    details[case["id"]] = f"fails without the hook too: {first_lines(control_text)}"
    return "error"


def main(argv: list[str]) -> int:
    mutate = "--mutate" in argv
    survivors_file = MUTATION_SURVIVORS if mutate else FAULT_SURVIVORS
    trace = json.loads(Path(argv[0]).read_text())
    only = option(argv, "--sdk")
    limit = int(option(argv, "--limit") or 0) or None
    cases = {c["id"]: c for c in json.loads(CASES.read_text())["cases"]}
    pairs = swept_pairs(trace, cases, only)
    if not pairs:
        print(f"Nothing to sweep: {argv[0]} has no host SDK call of a known case"
              f"{f' for {only}' if only else ''} ({len(trace)} traced runs). Was the conformance run traced?",
              file=sys.stderr)
        return 1
    chosen_seed = seed(argv)
    items = sample(pairs, limit, chosen_seed)
    if limit:
        print(f"Sweeping {len(items)} of {len(pairs)} SDK/operation pairs, seed {chosen_seed} (repeat with --seed {chosen_seed})",
              flush=True)
    if not getattr(run._tool_run, "keeps_output", False):
        run._tool_run = keep_runner_output(run._tool_run)
    run.use_hooked_library()
    run.prepare_managed_runners(sorted({sdk for sdk, _ in items}))
    attempt_one = attempt_mutation if mutate else attempt_fault
    survivors: dict[str, dict[str, str]] = {}
    vacuous: dict[str, dict[str, str]] = {}
    killed: set[tuple[str, str]] = set()
    undecided: list[str] = []
    for sdk, op in items:
        details: dict[str, str] = {}
        status, case_id = detect(candidate_cases(trace, cases, sdk, op),
                                 lambda case_id: attempt_one(sdk, op, cases[case_id], details))
        if status == "killed":
            killed.add((sdk, op))
            print(f"killed   {sdk} {op} ({case_id})", flush=True)
        elif status == "vacuous":
            vacuous.setdefault(sdk, {})[op] = case_id
            print(f"vacuous  {sdk} {op} ({case_id}): Rust's answer has nothing to poison", flush=True)
        elif status == "error":
            undecided.append(f"{sdk}: '{op}' was not decided: case {case_id} {details[case_id]}")
            print(f"ERROR    {sdk} {op} ({case_id}): {details[case_id]}", flush=True)
        else:
            survivors.setdefault(sdk, {})[op] = case_id
            print(f"SURVIVED {sdk} {op} (no case detects it; first tried {case_id})", flush=True)
    if vacuous:
        print(f"{sum(map(len, vacuous.values()))} vacuous pairs (no case poisons Rust's answer): "
              + ", ".join(f"{sdk} {op}" for sdk, ops in sorted(vacuous.items()) for op in sorted(ops)), flush=True)
    if undecided:
        print("Not decided (a timeout or a failure for another reason is not a detection):\n"
              + "\n".join(f"- {e}" for e in undecided), file=sys.stderr)
    out = option(argv, "--out")
    if mutate and out:
        # Hand the case-based survivors and vacuous pairs to check_unit_test_mutation.py, which tries to prove them
        # with each SDK's own unit tests and compares what neither can prove with mutation_survivors.json.
        report = {"seed": chosen_seed,
                  "survivors": {sdk: dict(sorted(v.items())) for sdk, v in sorted(survivors.items())},
                  "vacuous": {sdk: dict(sorted(v.items())) for sdk, v in sorted(vacuous.items())},
                  "swept": sorted([sdk, op] for sdk, op in items)}
        Path(out).write_text(json.dumps(report, indent=2) + "\n")
        print(f"Wrote {len(items)} swept pairs, {sum(map(len, survivors.values()))} case survivors, "
              f"{sum(map(len, vacuous.values()))} vacuous pairs")
        return 1 if undecided else 0
    known = json.loads(survivors_file.read_text())["survivors"] if survivors_file.exists() else {}
    if "--update" in argv:
        merged = {sdk: {op: {"case": case, "reason": known.get(sdk, {}).get(op, {}).get("reason", "unreviewed")}
                        for op, case in sorted(v.items())} for sdk, v in survivors.items()}
        survivors_file.write_text(json.dumps({"schema_version": 1, "survivors": merged}, indent=2) + "\n")
        print(f"Wrote {survivors_file.name}: {sum(len(v) for v in merged.values())} survivors")
        return 1 if undecided else 0
    swept = set(items)
    change = "a poisoned Rust answer" if mutate else "a Rust failure"
    errors = list(undecided)
    for sdk, ops in known.items():
        for op, row in ops.items():
            if not str(row.get("reason", "")).strip() or row["reason"] == "unreviewed":
                errors.append(f"{sdk}: survivor '{op}' needs a reviewed reason in {survivors_file.name}")
    for sdk, ops in survivors.items():
        for op, case_id in ops.items():
            if op not in known.get(sdk, {}):
                errors.append(f"{sdk}: '{op}' survives {change} in case {case_id}; the SDK is computing it locally")
    for sdk, ops in known.items():
        for op in ops:
            if not only and not limit and (sdk, op) not in swept:
                errors.append(f"{sdk}: '{op}' is listed as a survivor but no case reaches it (it was not swept); remove it (stale)")
            if (sdk, op) in killed:
                errors.append(f"{sdk}: '{op}' no longer survives; remove it from {survivors_file.name} (ratchet)")
    if errors:
        print("Fault-injection check failed:\n" + "\n".join(f"- {e}" for e in errors), file=sys.stderr)
        return 1
    print(f"Fault-injection check passed: {len(items)} SDK/operation pairs swept, {sum(map(len, survivors.values()))} known survivors.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
