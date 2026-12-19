#!/usr/bin/env python3
"""Check the source evidence that every SDK operation call is owned by Rust: SDK declaration -> native bridge -> Rust source.

All six SDKs are generated from the Rust-owned description (sdks/generator/describe/api.json), so ownership is checked on the
real sources, per Rust operation, the same way for every SDK:

  1. declaration  for every operation of the ABI manifest the SDK names, the SDK has a callable (a method, function or
                  constructor with a body, found with tree-sitter and with comments removed) whose body spells the
                  operation and hands it to the SDK's generated native call: the call path of a public declaration. The
                  operations an SDK does not name are exactly the ones the description marks `internal`, the same in every
                  SDK;
  2. file         that callable lives in a file the generator writes (its own output list, not a banner), so no
                  hand-written code owns an operation;
  3. bridge       the SDK's native binding file(s) name the C ABI entry the call reaches (`ish_ffi_call`), and the loader
                  resolves it from the one Rust library;
  4. Rust         the operation is a dispatcher operation of the Rust core: it is in the ABI manifest and spelled by a Rust
                  source file of crates/ish-core/src, the implementation that decides the call.

Limit: the check is static. It proves the declaration-to-bridge-to-Rust link of every operation in every SDK, not every runtime
branch.
"""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_portable_abi_parity as portable  # noqa: E402
import generated_sdks  # noqa: E402

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "generator"))
import check_generated  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
MANIFEST = ROOT / "sdks/c/abi/operations.json"
DESCRIPTION = ROOT / "sdks/generator/describe/api.json"
CORE = ROOT / "crates/ish-core/src"
# the native binding of each SDK: the file(s) that call the C ABI entry
BINDINGS = {
    "python": ("sdks/python/src/ish/_kernel.py",),
    "typescript": ("sdks/typescript/src/native.ts",),
    "go": ("sdks/go/internal/native/native.go",),
    "csharp": ("sdks/csharp/native/Native.g.cs",),
    "java": ("sdks/java/src/main/java/io/github/ishharness/internal/Native.java",),
    "rust": ("crates/ish-harness/src/runtime.rs",),
}
ENTRY = "ish_ffi_call"
LITERAL = re.compile(r"""["'`]([a-z_0-9]+(?:\.[a-z_0-9]+)+)["'`]""")


def rust_spelled() -> dict[str, str]:
    """operation -> the first Rust core source (not a test module) that spells it."""
    found: dict[str, str] = {}
    for path in sorted(CORE.rglob("*.rs")):
        if "test" in path.name:
            continue
        for match in LITERAL.finditer(path.read_text(encoding="utf-8", errors="ignore")):
            found.setdefault(match.group(1), path.relative_to(ROOT).as_posix())
    return found


def main() -> int:
    manifest = set(json.loads(MANIFEST.read_text(encoding="utf-8"))["operations"])
    if not manifest:
        raise ValueError("source ownership requires a nonempty operation manifest")
    described = json.loads(DESCRIPTION.read_text(encoding="utf-8"))["operations"]
    internal = {op for op, spec in described.items() if spec["internal"]}
    rust = rust_spelled()
    issues: list[str] = []
    counts: dict[str, int] = {}
    unreached: dict[str, set[str]] = {}
    generator_output = check_generated.render_all()
    for sdk, root in portable.SDK_ROOTS.items():
        indexed = portable.index_sdk_callables(sdk, root)
        reached = {op for op in manifest if portable.operation_reaches_binding(sdk, root, op, indexed=indexed)}
        counts[sdk] = len(reached)
        unreached[sdk] = manifest - reached
        for op in sorted(unreached[sdk] - internal):
            issues.append(f"{sdk}: operation '{op}' has no callable that spells it and reaches the native call")
        for path in BINDINGS[sdk]:
            text = (ROOT / path).read_text(encoding="utf-8", errors="ignore") if (ROOT / path).is_file() else ""
            if ENTRY not in text:
                issues.append(f"{sdk}: native binding {path} does not name the C ABI entry {ENTRY}")
        target, files = generator_output[sdk]
        written = {(target.OUT / rel).resolve() for rel in files}
        for path in portable.sdk_source(root):
            text = path.read_text(encoding="utf-8", errors="ignore")
            if path.resolve() not in written and any(f'"{op}"' in text for op in manifest):
                issues.append(f"{sdk}: {path.relative_to(ROOT)} spells an operation but the generator does not write it")
    if len({frozenset(v) for v in unreached.values()}) > 1:
        issues.append("the SDKs do not reach the same operations: " + "; ".join(f"{s} misses {len(v)}" for s, v in unreached.items()))
    for op in sorted(manifest):
        if op not in rust and op not in internal:
            issues.append(f"Rust: operation '{op}' is in the manifest but no crates/ish-core/src file spells it")
    issues.extend(f"generated SDK coverage: {problem}" for problem in generated_sdks.verify())
    for sdk, n in counts.items():
        print(f"  {sdk}: {n}/{len(manifest)} operations have a declaration -> native call path ({len(unreached[sdk])} internal, not exposed)")
    if issues:
        print(f"FAIL: {len(issues)} source ownership issues", file=sys.stderr)
        for issue in issues[:100]:
            print(f"  - {issue}", file=sys.stderr)
        return 1
    print(generated_sdks.SUMMARY)
    print(f"PASS: {len(manifest)} Rust operations; every SDK operation call is a generated declaration -> native bridge -> Rust source path")
    print("LIMIT: verified call paths are static and bounded; this check does not model every conditional branch, dynamic dispatch target, or arbitrary runtime behavior.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
