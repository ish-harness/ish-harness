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
generated), COMMITTED (the generated files that stay in git, relative to OUT: the SDK README) and
render(spec) -> {relative path: text}. Generated output is not committed: the repository's .gitignore lists every file a
target writes except the COMMITTED ones, so run this script once after cloning and before building or testing any SDK.

Usage:
  generate.py [--target NAME ...]            write the outputs
  generate.py [--target NAME ...] --check    write nothing; exit 1 if a generator fails, a COMMITTED output (the README) differs
                                             from what the generator writes, or an SDK source file is not written by the generator
"""

from __future__ import annotations

import argparse
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from spec import ROOT, Spec  # noqa: E402
import wire_catalog  # noqa: E402
from targets import c_abi, csharp, go, go_runner, java, java_runner, member_samples, python, python_runner, rust, rust_runner, typescript  # noqa: E402

TARGETS = {t.NAME: t for t in (c_abi, go, go_runner, csharp, java, java_runner, member_samples, python, python_runner, rust, rust_runner, typescript)}


# What is not SDK source, as EXACT roots under each SDK's tree (the target's SOURCE_ROOT), by kind: the SDK's own tests, its conformance
# runner (written by its own target where one exists) and build output. Only these folders: a folder that merely has such a name somewhere
# else (`ish/tests/`, `src/ish/examples/`, `src/bin/`, `internal/cmd/`, `src/dist/`) holds SDK source like its neighbours, and a file in it
# that the generator does not write fails `--check`.
TEST_ROOTS = {"go": ("tests",), "csharp": ("tests",), "java": ("src/test",), "python": ("tests",), "rust": ("tests", "src/tests"), "typescript": ("test",)}
RUNNER_ROOTS = {"go": ("cmd/conformance",), "csharp": ("conformance",), "java": ("conformance",)}
BUILD_ROOTS = {"csharp": ("bin", "obj"), "java": ("target",), "python": (".venv",), "rust": ("target",), "typescript": ("node_modules", "dist")}
NOT_SDK_SOURCE = {name: TEST_ROOTS.get(name, ()) + RUNNER_ROOTS.get(name, ()) + BUILD_ROOTS.get(name, ()) for name in TEST_ROOTS}
SOURCE_SUFFIXES = {".go", ".c", ".h", ".cs", ".java", ".py", ".ts", ".mts", ".js", ".mjs", ".cjs", ".rs"}


def under(relative: Path, roots) -> bool:
    """Whether `relative` (a path under an SDK's tree) lies in one of the exact `roots`."""
    return any(relative.is_relative_to(root) for root in roots)


def is_sdk_source(name: str, relative: Path) -> bool:
    """Whether the file at `relative` under the tree of target `name` is SDK source: every file outside the target's NOT_SDK_SOURCE roots."""
    return not under(relative, NOT_SDK_SOURCE.get(name, ()))


def unknown_sources(target, files: dict[str, str]) -> list[str]:
    """Source files under the SDK's tree (target.SOURCE_ROOT) that the generator does not write: a hand-written file, or one
    that merely carries a copied banner, is found here whatever it says about itself."""
    root = getattr(target, "SOURCE_ROOT", None)
    if root is None:
        return []
    written = {(target.OUT / rel).resolve() for rel in files}
    found = []
    for path in sorted(root.rglob("*")):
        relative = path.relative_to(root)
        if path.is_file() and path.suffix in SOURCE_SUFFIXES and is_sdk_source(target.NAME, relative) and path.resolve() not in written:
            found.append(relative.as_posix())
    return found


def run_target(target, spec, check: bool, files: dict[str, str] | None = None) -> int:
    files = target.render(spec) if files is None else files
    label = str(target.OUT.relative_to(ROOT))
    committed = set(getattr(target, "COMMITTED", ()))
    stale = []
    for rel, text in sorted(files.items()):
        path = target.OUT / rel
        current = path.read_text(encoding="utf-8") if path.exists() else None
        if current != text:
            stale.append(rel)
            if not check:
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(text, encoding="utf-8")
    # A committed output that differs is stale, and so is a generated file that exists on disk but differs from what the emitter writes now
    # (the tree was not regenerated after an emitter or Rust change). A generated file that is absent is not stale: output is git-ignored and
    # not written until the first run.
    if check:
        stale = [r for r in stale if r in committed or (target.OUT / r).exists()]
    # files that are no longer generated must not linger
    owned = {p.relative_to(target.OUT).as_posix() for d in target.OWNED_DIRS for p in (target.OUT / d).glob("*") if p.is_file()}
    owned -= set(getattr(target, "HAND_WRITTEN", ()))  # a kernel file kept in an owned directory (same package)
    lingering = sorted(owned - set(files))
    unknown = [r for r in unknown_sources(target, files) if r not in lingering]
    if check:
        stale += [f"{r} (no longer generated)" for r in lingering]
        stale += [f"{r} (not written by the generator: an SDK source file must be generated, byte for byte)" for r in unknown]
        if stale:
            print(f"{label}: an output differs from the generator (committed or on disk), or a source file is not generated; run sdks/generator/generate.py:", *stale, sep="\n  ", file=sys.stderr)
            return 1
        print(f"{label}: generator ran cleanly ({len(files)} files); committed output matches ({len(committed)} file(s))")
        return 0
    for rel in lingering:
        (target.OUT / rel).unlink()
    if unknown:
        print(f"{label}: source files the generator does not write (remove them, or generate them):", *unknown, sep="\n  ", file=sys.stderr)
        return 1
    print(f"{label}: wrote {len(stale)} changed file(s) of {len(files)}" + (f", removed {len(lingering)}" if lingering else ""))
    return 0


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--check", action="store_true", help="write nothing; fail if a generator fails, a committed output differs or an SDK source file is not generated")
    ap.add_argument("--target", action="append", choices=sorted(TARGETS), help="default: every target")
    ap.add_argument("--skip-target", action="append", choices=sorted(TARGETS), default=[],
                    help="leave a target out (for a machine that lacks its tools, e.g. Go for `go` and `go-runner`); the targets left out are named in the output")
    args = ap.parse_args()
    names = [name for name in (args.target or sorted(TARGETS, reverse=True)) if name not in args.skip_target]
    for name in args.skip_target:
        print(f"skipped target (--skip-target): {name}")
    # The C ABI target comes first and the spec reads what it renders, so a stale ish.h or operations.json never feeds
    # the other targets (and --check compares them against the current Rust source).
    abi = c_abi.render()
    status = run_target(c_abi, None, args.check, abi) if c_abi.NAME in names else 0
    status = max(status, wire_catalog.sync(args.check))
    spec = Spec(header_text=abi[c_abi.HEADER], ops_text=abi[c_abi.MANIFEST])
    return max([status] + [run_target(TARGETS[name], spec, args.check) for name in names if name != c_abi.NAME])


if __name__ == "__main__":
    sys.exit(main())
