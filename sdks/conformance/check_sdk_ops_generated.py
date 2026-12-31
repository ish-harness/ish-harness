#!/usr/bin/env python3
"""Enforce that every SDK reaches Rust operations only through names the generator wrote from the Rust manifest.

All six SDKs (Python, TypeScript, Go, C#, Java, Rust) are generated from sdks/generator/describe/api.json, which is built from
``sdks/c/abi/operations.json``. For each SDK this gate scans the generated sources (tests and build output excluded) for string
literals that are operation names and requires

1. no spelled name is outside the manifest (a typo or an invented operation fails), and
2. every manifest operation is spelled by the SDK unless the description marks it `internal` (an operation Rust uses between its
   own layers that no host call reaches), and the set of unreached operations is the same for every SDK, and
3. sdks/generator/check_generated.py passes (checked-in output equals generator output, banners, no operation name in the loader
   and native-binding files), and
4. every operation the description says an SDK is meant to call (generated_sdks.required_operations) is called by the SDK's
   code outside its uncalled typed layer (which spells them all): its name, or a constant holding it, is an argument of one of the
   SDK's call forms, or the native entry that stands for it is called. A name in a constant nobody passes on, a message or a
   docstring is no call.

Together these make each SDK's operation set exactly the Rust manifest and make an SDK that invents, mistypes or drops an
operation fail CI.
"""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import generated_sdks  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
def main() -> int:
    failures = generated_sdks.verify()
    if failures:
        print("SDK operation generation check failed:", file=sys.stderr)
        print("\n".join(f"- {f}" for f in failures), file=sys.stderr)
        return 1
    print("SDK operation generation check passed for", ", ".join(generated_sdks.SOURCES))
    print(generated_sdks.SUMMARY)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
