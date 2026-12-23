#!/usr/bin/env python3
"""No source of the release and no generated SDK declares anything deprecated: ish removes an API, it does not keep the old one beside the new.

    python3 sdks/conformance/check_no_deprecated.py [FOLDER ...]

Reads `crates` and `sdks` (or the folders given), the generated SDKs included, so run `sdks/generator/generate.py` first. A marker is what the
language's own tools read: `#[deprecated]`, `@Deprecated` and `@deprecated`, `[Obsolete]`, Go's `Deprecated:` paragraph, Python's
`DeprecationWarning`, C's `deprecated` attribute, and `"deprecated": true` in a schema or a manifest. The word in prose, such as a model its provider calls deprecated, is none.

Exit status: 0 no marker, 1 a marker, 2 the check proved nothing (a missing folder, or an SDK that is not generated).
"""

from __future__ import annotations

import os
import re
import sys
from collections.abc import Iterator
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SKIPPED = frozenset({"node_modules", "target", "dist", ".venv", "__pycache__", ".git", ".pytest_cache", ".ruff_cache"})
MARKERS = {
    ".rs": r"#!?\[\s*(?:cfg_attr\([^\]]*)?deprecated\b",
    **dict.fromkeys((".py", ".pyi"), r"@(?:\w+\.)*deprecated\b|\b(?:Pending)?DeprecationWarning\b"),
    ".go": r"^\s*(?://|\*)?\s*Deprecated:",
    ".cs": r"\[(?:\"(?:[^\"\\\n]|\\.)*\"|[^\]\"])*?\bObsolete(?:Attribute)?\s*[(,\]]",  # at any place of an attribute list
    ".java": r"@(?:java\.lang\.)?[Dd]eprecated\b",
    **dict.fromkeys((".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"), r"@deprecated\b"),
    ".json": r"\"deprecated\"\s*:(?!\s*false\b)",
    **dict.fromkeys((".h", ".hpp", ".c", ".cc", ".cpp"), r"\[\[deprecated\b|__attribute__\s*\(\(\s*(?:__)?deprecated|__declspec\(\s*deprecated"),
    ".toml": r"^\s*deprecated\s*=\s*(?!false\b)|\bstatus\s*=\s*\"deprecated\"",
}
# The generator writes all six languages, so the markers of each count in it.
GENERATOR = ROOT / "sdks" / "generator"
ANY = "|".join(dict.fromkeys(f"(?:{pattern})" for pattern in MARKERS.values()))
# This check and its test name the markers.
EXEMPT = frozenset({Path(__file__).resolve(), ROOT / "sdks/conformance/tests/test_check_no_deprecated.py"})
# One generated file per SDK: without them the check would pass over an SDK that is not there.
GENERATED = (
    "sdks/python/src/ish/facades.py", "sdks/typescript/src/index.ts", "sdks/go/ish/top.go", "sdks/csharp/ish/Classes.g.cs",
    "sdks/java/src/main/java/io/github/ishharness/Agent.java", "crates/ish-harness/src/classes.rs",
)


def sources(folder: Path) -> Iterator[Path]:
    for base, folders, files in os.walk(folder):
        built = {"bin", "obj"} if any(name.endswith(".csproj") for name in files) else set()
        folders[:] = sorted(set(folders) - SKIPPED - built)
        yield from (Path(base, name) for name in sorted(files) if Path(name).suffix in MARKERS)


def markers(path: Path) -> list[str]:
    """`file:line: text` of each marker in the file."""
    pattern = ANY if path.is_relative_to(GENERATOR) else MARKERS[path.suffix]
    text = path.read_text(encoding="utf-8")
    lines = text.split("\n")
    numbers = sorted({text.count("\n", 0, m.end() - 1) for m in re.finditer(pattern, text, re.M)})
    return [f"{path}:{number + 1}: {lines[number].strip()[:160]}" for number in numbers]


def main(argv: list[str]) -> int:
    folders = [Path(name).resolve() for name in argv] or [ROOT / "crates", ROOT / "sdks"]
    absent = [str(folder) for folder in folders if not folder.is_dir()] + ([] if argv else [name for name in GENERATED if not (ROOT / name).is_file()])
    if absent:
        print(f"not there, so nothing is proved: {', '.join(absent)} (run sdks/generator/generate.py)", file=sys.stderr)
        return 2
    read = [path for folder in folders for path in sources(folder) if path not in EXEMPT]
    found = [line for path in read for line in markers(path)]
    for line in found:
        print(line)
    print(f"deprecated markers: {len(found)} in {len(read)} files", file=sys.stderr)
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
