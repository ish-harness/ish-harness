#!/usr/bin/env python3
"""Generate the C ABI header and operation manifest (sdks/c), the Go, C# and Java SDKs (sdks/go, sdks/csharp,
sdks/java), the Python SDK module and the TypeScript SDK (sdks/typescript: every source file, the
native binding included) from Rust-owned specs plus language-specific spec data. Python stdlib only.

  targets/c_abi.py     emits sdks/c/include/ish.h and sdks/c/abi/operations.json from crates/ish-core/src (rendered
                       first: every other target reads them through spec.py)
  spec.py              reads and normalises the Rust-owned inputs (shared by every target)
  targets/go.py        emits sdks/go
  targets/csharp.py    emits sdks/csharp
  targets/java.py      emits sdks/java
  targets/python.py     emits the Python SDK module (sdks/python/src/ish)
  targets/typescript.py emits sdks/typescript (src/*.ts, package.json, tsconfig.json) from the SDK
                        description through emit/typescript.py

Each target module exposes NAME, OUT (its output directory), OWNED_DIRS (directories in which every file must be
generated) and render(spec) -> {relative path: text}. Hand-written code lives only in each target's kernel directory.

Usage:
  generate.py [--target NAME ...]            rewrite the outputs
  generate.py [--target NAME ...] --check    exit 1 if any checked-in output is stale
"""

from __future__ import annotations

import argparse
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
sys.path.insert(0, str(Path(__file__).resolve().parent / "targets"))

from spec import ROOT, Spec  # noqa: E402
from targets import c_abi, csharp, go, go_runner, java, java_runner, python, python_runner, rust, rust_runner, typescript  # noqa: E402

TARGETS = {t.NAME: t for t in (c_abi, go, go_runner, csharp, java, java_runner, python, python_runner, rust, rust_runner, typescript)}


def run_target(target, spec, check: bool, files: dict[str, str] | None = None) -> int:
    files = target.render(spec) if files is None else files
    label = str(target.OUT.relative_to(ROOT))
    stale = []
    for rel, text in sorted(files.items()):
        path = target.OUT / rel
        current = path.read_text(encoding="utf-8") if path.exists() else None
        if current != text:
            stale.append(rel)
            if not check:
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(text, encoding="utf-8")
    # files that are no longer generated must not linger
    owned = {p.relative_to(target.OUT).as_posix() for d in target.OWNED_DIRS for p in (target.OUT / d).glob("*") if p.is_file()}
    owned -= set(getattr(target, "HAND_WRITTEN", ()))  # a kernel file kept in an owned directory (same package)
    lingering = sorted(owned - set(files))
    if check:
        stale += [f"{r} (no longer generated)" for r in lingering]
        if stale:
            print(f"{label} is stale; run sdks/generator/generate.py:", *stale, sep="\n  ", file=sys.stderr)
            return 1
        print(f"{label} is up to date ({len(files)} files)")
        return 0
    for rel in lingering:
        (target.OUT / rel).unlink()
    print(f"{label}: wrote {len(stale)} changed file(s) of {len(files)}" + (f", removed {len(lingering)}" if lingering else ""))
    return 0


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--check", action="store_true", help="fail if checked-in output is stale")
    ap.add_argument("--target", action="append", choices=sorted(TARGETS), help="default: every target")
    args = ap.parse_args()
    names = args.target or sorted(TARGETS, reverse=True)
    # The C ABI target comes first and the spec reads what it renders, so a stale ish.h or operations.json never feeds
    # the other targets (and --check compares them against the current Rust source).
    abi = c_abi.render()
    status = run_target(c_abi, None, args.check, abi) if c_abi.NAME in names else 0
    spec = Spec(header_text=abi[c_abi.HEADER], ops_text=abi[c_abi.MANIFEST])
    return max([status] + [run_target(TARGETS[name], spec, args.check) for name in names if name != c_abi.NAME])


if __name__ == "__main__":
    sys.exit(main())
