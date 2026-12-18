#!/usr/bin/env python3
"""Write ``MIGRATING-0.2.md`` at the repository root from ``docs/design/simple-api-before-after.md``.

The guide is the before/after list of every 0.1.8 public symbol (Python shown; the other five SDKs change identically,
spelled per the host-ergonomics table of ``sdks/README.md``), re-titled for readers of the release instead of reviewers of
the design. The output depends only on the input file, so running it twice gives the same bytes.

    migration_guide.py            write MIGRATING-0.2.md
    migration_guide.py --check    write nothing; exit 1 if MIGRATING-0.2.md differs from what the list generates
"""

from __future__ import annotations

import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "docs/design/simple-api-before-after.md"
TARGET = ROOT / "MIGRATING-0.2.md"
BLOB = "https://github.com/ish-harness/ish-harness/blob/main"

TITLE = "# Before and after: every public symbol (Python)"
INTRO_START = "Companion to [simple-agent-api.md]"
INTRO_END = "## Summary"

NEW_TITLE = "# Migrating from 0.1.8 to 0.2.0"
NEW_INTRO = f"""0.2.0 replaces the client and request API of 0.1.8 with a surface of plain values: there is no `IshClient` and no
`ClientOptions`, an `Agent`, a `Tool` or a `Sandbox` is built from its members, tools are plain functions, and the request,
response and error types move to `types` and `errors`. There is no compatibility layer: every old name below is gone.

This guide lists every public symbol of the 0.1.8 Python SDK and what it becomes. Python is shown; the other five SDKs
(TypeScript, Go, C#, Java and the Rust crate) change identically, spelled per the
[host-ergonomics table]({BLOB}/sdks/README.md#host-ergonomics-layer-the-only-allowed-differences). The numbered rules
are those of the [design document]({BLOB}/docs/design/simple-agent-api.md), and the
[tour]({BLOB}/docs/design/simple-api-tour.md) writes one program per language that uses every new symbol.

Sections 1-4 are written by hand. Sections 5 and 6 are generated from the SDK description and the 0.1.8 API lock: they
cover every facade method and every `IshClient` method of 0.1.8. Async forms (`*_async`) and context-manager methods are
left out; each `_async` method changes exactly like its blocking twin.

"""


def render(source: str) -> str:
    start = source.index(INTRO_START)
    end = source.index(INTRO_END)
    text = source[:start].replace(TITLE, NEW_TITLE, 1) + NEW_INTRO + source[end:]
    text = text.replace("| Proposed |", "| 0.2.0 |").replace("After (proposed)", "After (0.2.0)")
    text = text.replace("](simple-agent-api.md", f"]({BLOB}/docs/design/simple-agent-api.md")
    text = text.replace("](simple-api-required-audit.md", f"]({BLOB}/docs/design/simple-api-required-audit.md")
    text = text.replace("](simple-api-tour.md", f"]({BLOB}/docs/design/simple-api-tour.md")
    return text if text.endswith("\n") else text + "\n"


def main(argv: list[str]) -> int:
    text = render(SOURCE.read_text(encoding="utf-8"))
    if "--check" in argv:
        if not TARGET.exists() or TARGET.read_text(encoding="utf-8") != text:
            print(f"FAIL: {TARGET.name} differs from {SOURCE.relative_to(ROOT)}; run sdks/generator/migration_guide.py")
            return 1
        print(f"PASS: {TARGET.name} is generated from {SOURCE.relative_to(ROOT)}")
        return 0
    TARGET.write_text(text, encoding="utf-8", newline="\n")
    print(f"wrote {TARGET.relative_to(ROOT)} ({len(text.splitlines())} lines)")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
