#!/usr/bin/env python3
"""Check pending_items.json: the operations whose feature is not built yet.

A pending operation has its schema, its dispatch and its SDK methods, and answers the error `unavailable` with
`details.reason` `not_built`. The list exempts nothing from any other gate. This check fails when the file is malformed,
lists an operation twice, or lists one that the Rust dispatcher (sdks/c/abi/operations.json) does not have. The list must
equal the operations that `not_built("session.x")` names in the session sources of ish-engine: an entry leaves with its
stub, and a stub does not stay without an entry. `cases` names the cases of cases.json that need such a feature and fail
until it is built; each must exist.

    check_pending_items.py                  the check above
    check_pending_items.py --require-empty  also fail, naming each entry, while anything is listed (a release)
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
PENDING = HERE / "pending_items.json"
CASES = HERE / "cases.json"
MANIFEST = ROOT / "sdks/c/abi/operations.json"
SOURCES = ROOT / "crates/ish-engine/src/session"

COMMENT = re.compile(r"^\s*//.*$", re.MULTILINE)
CALL = re.compile(r"\bnot_built\(\s*([^)]*?)\s*,?\s*\)")
NAME = re.compile(r'"([a-z_.]+)"')


def stubs(sources: Path) -> tuple[set[str], list[str]]:
    """The operations the sources answer `not_built` for, and what cannot be read. Test files are left out."""
    files = [f for f in sorted(sources.rglob("*.rs")) if f.stem != "tests" and not f.stem.endswith("_tests")]
    if not files:
        return set(), [f"no Rust source in {sources}"]
    found: set[str] = set()
    failures = []
    for file in files:
        for argument in CALL.findall(COMMENT.sub("", file.read_text(encoding="utf-8"))):
            name = NAME.fullmatch(argument)
            if name:
                found.add(name[1])
            else:
                failures.append(f"{file.name}: not_built({argument}) does not name its operation as a text")
    return found, failures


def check(document: object, operations: list[str], case_ids: list[str], built_as_stub: set[str]) -> list[str]:
    if not isinstance(document, dict) or set(document) != {"schema_version", "pending", "cases"} or document["schema_version"] != 1:
        return ["pending_items.json must be {\"schema_version\": 1, \"pending\": [operation, ...], \"cases\": [case id, ...]}"]
    pending = document["pending"]
    if not isinstance(pending, list) or not all(isinstance(op, str) for op in pending):
        return ["`pending` must be a list of operation names"]
    cases = document["cases"]
    if not isinstance(cases, list) or not all(isinstance(case, str) for case in cases):
        return ["`cases` must be a list of case ids"]
    failures = [f"'{op}' is listed twice" for op in sorted({op for op in pending if pending.count(op) > 1})]
    if not operations:
        failures.append("the ABI manifest lists no operation")
    known = set(operations)
    failures += [f"'{op}' is no operation of the ABI manifest" for op in sorted(set(pending) - known)]
    failures += [f"'{op}' is listed, but no session source answers not_built for it: delete the entry" for op in sorted(set(pending) - built_as_stub)]
    failures += [f"'{op}' answers not_built, but is not listed" for op in sorted(built_as_stub - set(pending))]
    failures += [f"'{case}' is listed twice" for case in sorted({case for case in cases if cases.count(case) > 1})]
    failures += [f"'{case}' is no case of cases.json" for case in sorted(set(cases) - set(case_ids))]
    return failures


def left(document: object) -> list[str]:
    """What a release cannot have: every entry."""
    entries = document if isinstance(document, dict) else {}
    return [f"the operation '{op}' is not built" for op in entries.get("pending") or []] + [
        f"the case '{case}' fails until its feature is built" for case in entries.get("cases") or []
    ]


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Check the list of operations that are not built yet.")
    parser.add_argument("--require-empty", action="store_true", help="fail while the list has an entry")
    options = parser.parse_args(argv)
    document = json.loads(PENDING.read_text(encoding="utf-8"))
    case_ids = [case["id"] for case in json.loads(CASES.read_text(encoding="utf-8"))["cases"]]
    found, failures = stubs(SOURCES)
    failures += check(document, json.loads(MANIFEST.read_text(encoding="utf-8"))["operations"], case_ids, found)
    if options.require_empty:
        failures += left(document)
    if failures:
        print("Pending items check failed:", file=sys.stderr)
        print("\n".join(f"- {f}" for f in failures), file=sys.stderr)
        return 1
    print(f"Pending items check passed: {len(document['pending'])} operations are not built yet")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
