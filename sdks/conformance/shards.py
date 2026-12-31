"""The conformance suite in parts that run at the same time, and the one report their results make.

``run.py --part I/N`` runs the cases ``split`` gives part I, each in every SDK it names, so the SDKs of one case are
compared inside one part. ``run.py --merge`` reads the N part files and refuses them unless they are exactly the parts of
this suite on this system: every part once, each with the cases ``split`` gives it, every SDK and case pair run or failed
exactly once. ``run.py`` then judges the joined results with the code a run in one piece uses.
"""

from __future__ import annotations

import hashlib
import json
import platform
import shutil
from pathlib import Path

SCHEMA = 1
# Seconds a case takes, roughly, where it is far from the usual. Only the balance of the parts depends on these numbers:
# which cases run, and how they are judged, does not.
SECONDS_PER_SDK = 1.5
BUILD_SECONDS = {"without_server": 800, "with_hooks": 200}  # the case builds a library and a runner of its own
KIND_SECONDS = {"tool_timeout_code": 440}
RUST_TESTS_SECONDS = 27  # each; all of them go to one part, so its `cargo test` builds are made once
# What the gates before the cases regenerate and the judgment of the results reads.
GATE_FILES = ("capabilities.json", "public-api-surface.json", "rust-public-api-surface.json", "rust-public-api-map.json")


def split(cases: list[dict], sdks: list[str], count: int) -> list[list[str]]:
    """The case ids of each of `count` parts, in suite order. Every case is in exactly one part; the result depends only on
    the arguments, so the parts and the merge agree on it."""
    if count < 1:
        raise SystemExit(f"a suite cannot be split into {count} parts")
    units: list[tuple[float, int, list[str]]] = []
    rust_tests: list[tuple[int, str]] = []
    for index, case in enumerate(cases):
        if case.get("kind") == "rust_tests":
            rust_tests.append((index, case["id"]))
            continue
        ran = len([sdk for sdk in sdks if sdk in case.get("sdks", sdks)])
        seconds = BUILD_SECONDS.get(case.get("library"), 0) + KIND_SECONDS.get(case.get("kind"), 0) + ran * SECONDS_PER_SDK
        units.append((seconds, index, [case["id"]]))
    if rust_tests:
        units.append((len(rust_tests) * RUST_TESTS_SECONDS, rust_tests[0][0], [case_id for _, case_id in rust_tests]))
    loads = [0.0] * count
    parts: list[list[str]] = [[] for _ in range(count)]
    for seconds, _index, ids in sorted(units, key=lambda unit: (-unit[0], unit[1])):
        least = min(range(count), key=lambda part: (loads[part], part))
        loads[least] += seconds
        parts[least] += ids
    order = {case["id"]: index for index, case in enumerate(cases)}
    return [sorted(part, key=order.__getitem__) for part in parts]


def parse_part(text: str) -> tuple[int, int]:
    """`I/N` as `(I, N)`, with 1 <= I <= N."""
    index, separator, count = text.partition("/")
    if not (separator and index.isdecimal() and count.isdecimal() and 1 <= int(index) <= int(count)):
        raise SystemExit(f"--part takes I/N with 1 <= I <= N, not {text!r}")
    return int(index), int(count)


def origin(cases_file: Path, system: str) -> dict:
    """What a part and the merge of the parts must share: the suite and the system it ran on (`expected_on` values are
    judged by the system that reads them)."""
    return {"cases_sha256": hashlib.sha256(cases_file.read_bytes()).hexdigest(), "system": system,
            "machine": platform.machine().lower()}


def _pairs_to_rows(table: dict) -> dict:
    return {f"{case}|{sdk}": sorted(rows) if isinstance(rows, set) else rows for (case, sdk), rows in table.items()}


def write_part(path: Path, part: tuple[int, int], cases: list[str], sdks: list[str], came_from: dict, report: dict,
               traces: dict, core_calls: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps({
        "schema_version": SCHEMA, "part": {"index": part[0], "count": part[1], "cases": cases}, "sdks": sdks,
        "origin": came_from, "results": report["results"], "errors": report["errors"],
        "traces": _pairs_to_rows(traces), "core_calls": _pairs_to_rows(core_calls),
    }) + "\n", encoding="utf-8")


def merge(files: list[Path], count: int, cases: list[dict], sdks: list[str], came_from: dict) -> tuple[dict, list, dict, dict]:
    """`(results, errors, traces, core_calls)` of the whole suite from the files of its `count` parts. Refuses anything
    but one file of every part, each holding what `split` gives that part, with every SDK and case pair once."""
    problems: list[str] = []
    expected_cases = split(cases, sdks, count)
    scoped = {case["id"]: [sdk for sdk in sdks if sdk in case.get("sdks", sdks)] for case in cases}
    loaded: dict[int, dict] = {}
    for path in files:
        try:
            data = json.loads(Path(path).read_text(encoding="utf-8"))
            index, of = data["part"]["index"], data["part"]["count"]
        except (OSError, ValueError, KeyError, TypeError) as error:
            problems.append(f"{path}: not a part file ({error})")
            continue
        if data.get("schema_version") != SCHEMA or of != count or not 1 <= index <= count:
            problems.append(f"{path}: part {index} of {of} (schema {data.get('schema_version')}) is not a part of {count}")
        elif index in loaded:
            problems.append(f"{path}: part {index} is given twice")
        else:
            loaded[index] = data
    problems += [f"part {index} of {count} is missing" for index in range(1, count + 1) if index not in loaded]

    results: dict[str, dict] = {}
    errors: list[dict] = []
    traces: dict[tuple[str, str], list] = {}
    core_calls: dict[tuple[str, str], set] = {}
    seen: set[tuple[str, str]] = set()
    for index, data in sorted(loaded.items()):
        if data.get("origin") != came_from:
            problems.append(f"part {index} ran another suite or on another system: {data.get('origin')} is not {came_from}")
        if data.get("sdks") != sdks:
            problems.append(f"part {index} ran the SDKs {data.get('sdks')}, not {sdks}")
        wanted = expected_cases[index - 1]
        if data["part"]["cases"] != wanted:
            problems.append(f"part {index} does not hold the cases of part {index}")
        own = {(case_id, sdk) for case_id in wanted for sdk in scoped[case_id]}
        failed = {(row["case"], row["sdk"]) for row in data["errors"]}
        ran = {(case_id, sdk) for case_id, by_sdk in data["results"].items() for sdk in by_sdk}
        for case_id, sdk in sorted(ran):
            if (case_id, sdk) in seen:
                problems.append(f"{case_id} {sdk} ran twice")
            elif (case_id, sdk) not in own:
                problems.append(f"part {index} ran {case_id} {sdk}, which is not one of its pairs")
        seen |= ran
        problems += [f"{case_id} {sdk} did not run (part {index})" for case_id, sdk in sorted(own - ran - failed)]
        for case_id, by_sdk in data["results"].items():
            results.setdefault(case_id, {}).update(by_sdk)
        errors += data["errors"]
        for name, table, make in (("traces", traces, lambda rows: [tuple(row) for row in rows]),
                                  ("core_calls", core_calls, set)):
            for key, rows in data[name].items():
                pair = tuple(key.split("|", 1))
                if pair not in own:
                    problems.append(f"part {index} holds {name} of {key}, which is not one of its pairs")
                table[pair] = make(rows)
    if problems:
        raise SystemExit("the parts do not make one run of the suite:\n- " + "\n- ".join(problems))
    # suite order, then SDK order: what a run in one piece writes
    ordered = {case["id"]: {sdk: results[case["id"]][sdk] for sdk in sdks if sdk in results.get(case["id"], {})}
               for case in cases}
    return ordered, errors, traces, core_calls


def save_gates(directory: Path, here: Path, came_from: dict) -> None:
    """Keeps what the gates regenerated, and says they passed: written only after every gate did."""
    directory.mkdir(parents=True, exist_ok=True)
    for name in GATE_FILES:
        shutil.copyfile(here / name, directory / name)
    (directory / "gates.json").write_text(json.dumps({"passed": True, "origin": came_from}) + "\n", encoding="utf-8")


def load_gates(directory: Path, here: Path, came_from: dict) -> None:
    """Takes over the gates another job passed for this suite on this system; anything else is refused."""
    try:
        stamp = json.loads((directory / "gates.json").read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        raise SystemExit(f"the gates before the cases did not pass: no {directory / 'gates.json'} ({error})") from error
    if stamp != {"passed": True, "origin": came_from}:
        raise SystemExit(f"the gates in {directory} are of another run: {stamp}")
    missing = [name for name in GATE_FILES if not (directory / name).is_file()]
    if missing:
        raise SystemExit(f"the gates in {directory} lack {missing}")
    for name in GATE_FILES:
        shutil.copyfile(directory / name, here / name)
