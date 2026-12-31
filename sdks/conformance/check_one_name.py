#!/usr/bin/env python3
"""One thing has one exported name in every SDK: no alias of a type, a constant or a method.

    python3 sdks/conformance/check_one_name.py

Reads the API locks (`sdks/generator/api/*.txt`), the description (`api.json`) and, for the re-exports a lock does not show, the generated
Rust and Python sources. A second name is
  * Go: `type A = p.B`, `const A = p.B` or `var A = p.B`. The same name in the package `ish` and in the package it comes from is one name.
  * Python: a public name bound to another name, or `from x import A as B` in a package's `__init__.py`.
  * TypeScript: `type A = B`, `const A: typeof B`, `export { A as B }`.
  * Rust: `pub type A = B`, `pub use a::A as B`.
  * every SDK: two methods of a class that make the same call with the same parameters.
C# and Java cannot export an alias of a type.

Exit status: 0 none, 1 a second name.
"""

from __future__ import annotations

import json
import re
import sys
from collections import defaultdict
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
LOCKS = ROOT / "sdks/generator/api"
API = ROOT / "sdks/generator/describe/api.json"
SOURCES = {"python": (ROOT / "sdks/python/src/ish", "__init__.py"), "rust": (ROOT / "crates/ish-harness/src", "*.rs")}
# An alias with parameters passes them on (`Future[T any] = core.Future[T]`); one without that fills in arguments is a type of its own.
PARAMETERS = r"(\[[^\]]*\]|<[^>]*>)?"
ARGUMENTS = r"(?(2)(?:\[[^\]]*\]|<[^>]*>))"
ALIASES = {
    "go": [rf"^(?:type|const|var) \w+\.(\w+){PARAMETERS} = (?:\w+\.)*([A-Za-z_]\w*){ARGUMENTS}$"],
    "python": [r"^[\w.]+: name (\w+)(?:: TypeAlias)? = (?:\w+\.)*([A-Za-z_]\w*)$", r"^\s*(?:from [\w.]+ import (?:.*, *)?)?(\w+) as (\w+)\b"],
    "typescript": [rf"^[\w.]+: export (?:declare )?type (\w+){PARAMETERS} = ([A-Z]\w*){ARGUMENTS};?$", r"^[\w.]+: export (?:declare )?const (\w+): typeof (\w+);?$",
                   r"export (?:type )?\{[^}]*?\b(\w+) as (\w+)"],
    "rust": [rf"^\s*pub type (\w+){PARAMETERS} = (?:\w+::)*([A-Z]\w*){ARGUMENTS};", r"^\s*pub use [^;]*?\b(\w+) as (\w+)"],
}
CONSTANTS = frozenset({"None", "True", "False"})


def aliases(language: str, text: str) -> list[str]:
    """`A = B` of each alias to another name in the text."""
    names = [(m.group(1), m.group(m.re.groups)) for pattern in ALIASES.get(language, []) for m in re.finditer(pattern, text, re.M)]
    return [f"{name} = {other}" for name, other in names if name != other and other not in CONSTANTS and not other.startswith("_")]


def twin_methods(classes: dict) -> list[str]:
    """The public methods of a class that make the same call with the same parameters."""
    problems = []
    for name, described in classes.items():
        same = defaultdict(list)
        for method in described["methods"]:
            same[json.dumps([method.get("call"), method.get("static"), method.get("params"), method.get("options")], sort_keys=True)].append(method["name"])
        problems += [f"{name}: {' and '.join(names)} are one method" for names in same.values() if len(names) > 1]
    return problems


def problems() -> list[str]:
    found = [f"{lock.stem}: {alias}" for lock in sorted(LOCKS.glob("*.txt")) for alias in aliases(lock.stem, lock.read_text(encoding="utf-8"))]
    for language, (folder, pattern) in SOURCES.items():
        files = sorted(folder.rglob(pattern))
        if not files:
            raise ValueError(f"no {language} sources in {folder}: run sdks/generator/generate.py")
        found += [f"{path.relative_to(ROOT)}: {alias}" for path in files for alias in aliases(language, path.read_text(encoding="utf-8"))]
    return found + twin_methods(json.loads(API.read_text(encoding="utf-8"))["classes"])


def main() -> int:
    found = problems()
    for line in found:
        print(line)
    print(f"second names: {len(found)}", file=sys.stderr)
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
