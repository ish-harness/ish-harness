#!/usr/bin/env python3
"""Check pending_items.json: the operations whose feature is not built yet.

A pending operation has its schema, its dispatch and its SDK methods, and answers the error `unavailable` with
`details.reason` `not_built`. The list exempts nothing from any other gate. This check fails when the file is malformed,
lists an operation twice, or lists one that the Rust dispatcher (sdks/c/abi/operations.json) does not have.
"""

from __future__ import annotations

import json
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
PENDING = HERE / "pending_items.json"
MANIFEST = HERE.parents[1] / "sdks/c/abi/operations.json"


def check(document: object, operations: list[str]) -> list[str]:
    if not isinstance(document, dict) or set(document) != {"schema_version", "pending"} or document["schema_version"] != 1:
        return ["pending_items.json must be {\"schema_version\": 1, \"pending\": [operation, ...]}"]
    pending = document["pending"]
    if not isinstance(pending, list) or not all(isinstance(op, str) for op in pending):
        return ["`pending` must be a list of operation names"]
    failures = [f"'{op}' is listed twice" for op in sorted({op for op in pending if pending.count(op) > 1})]
    if not operations:
        failures.append("the ABI manifest lists no operation")
    known = set(operations)
    failures += [f"'{op}' is no operation of the ABI manifest" for op in sorted(set(pending) - known)]
    return failures


def main() -> int:
    document = json.loads(PENDING.read_text(encoding="utf-8"))
    failures = check(document, json.loads(MANIFEST.read_text(encoding="utf-8"))["operations"])
    if failures:
        print("Pending items check failed:", file=sys.stderr)
        print("\n".join(f"- {f}" for f in failures), file=sys.stderr)
        return 1
    print(f"Pending items check passed: {len(document['pending'])} operations are not built yet")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
