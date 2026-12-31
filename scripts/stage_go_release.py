#!/usr/bin/env python3
"""Stage what a Go release commit holds beside the committed files, and nothing else (standard library only).

    stage_go_release.py --manifest dist/prepared/release-manifest.json

The released Go modules are the files the generator writes under sdks/go (git ignores them, so they are forced in) and the four
tested libraries the manifest lists. Any other file of the runner, ignored or not, stays out. The staged tree is checked before
the caller commits it. Run after sdks/generator/generate.py and after the libraries were copied into sdks/go/native.
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
GO = "sdks/go"
LIBRARIES = 4


def generator_outputs() -> list[str]:
    """Every file the generator writes under sdks/go, relative to the repository root."""
    sys.path.insert(0, str(ROOT / "sdks/generator"))
    import generate

    abi = generate.c_abi.render()
    spec = generate.Spec(header_text=abi[generate.c_abi.HEADER], ops_text=abi[generate.c_abi.MANIFEST])
    found = [(target.OUT / relative).resolve().relative_to(ROOT).as_posix()
             for target in (generate.go, generate.go_runner) for relative in target.render(spec)]
    return sorted(set(found))


def git(root: Path, *arguments: str) -> str:
    return subprocess.run(["git", *arguments], cwd=root, check=True, capture_output=True, text=True).stdout


def stage(root: Path, generated: list[str], libraries: list[str]) -> list[str]:
    """Stage exactly `generated` and `libraries` (relative to sdks/go/native); returns what the index gained or changed."""
    if len(libraries) != LIBRARIES:
        raise SystemExit(f"expected {LIBRARIES} native libraries, the manifest lists {libraries}")
    wanted = sorted({*generated, *(f"{GO}/native/{library}" for library in libraries)})
    outside = [path for path in wanted if not path.startswith(f"{GO}/") or ".." in path.split("/")]
    if outside:
        raise SystemExit(f"not under {GO}: {outside}")
    absent = [path for path in wanted if not (root / path).is_file() or (root / path).is_symlink()]
    if absent:
        raise SystemExit(f"missing or not a regular file: {absent}")
    if git(root, "diff", "--cached", "--name-only"):
        raise SystemExit("the index already holds changes")
    git(root, "add", "-f", "--", *wanted)
    staged = git(root, "diff", "--cached", "--name-only", "-z").rstrip("\0").split("\0")
    unexpected = sorted(set(staged) - set(wanted))
    tracked = set(git(root, "ls-files", "-z", "--", GO).split("\0"))
    lacking = sorted(set(wanted) - tracked)
    if unexpected or lacking:
        raise SystemExit(f"the staged tree is not the release: unexpected {unexpected}, lacking {lacking}")
    return staged


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--manifest", required=True, type=Path)
    args = parser.parse_args(argv)
    libraries = json.loads(args.manifest.read_text(encoding="utf-8"))["go_native"]
    staged = stage(ROOT, generator_outputs(), libraries)
    print(f"staged {len(staged)} files of the Go release:", *staged, sep="\n  ")
    return 0


if __name__ == "__main__":
    sys.exit(main())
