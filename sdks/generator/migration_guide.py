#!/usr/bin/env python3
"""Write the migration guides at the repository root from the before/after lists of ``docs/design``.

    MIGRATING-0.2.md    from docs/design/simple-api-before-after.md   (0.1.8 -> 0.2.0)
    MIGRATING-0.2.1.md  from docs/design/0.2.1-before-after.md        (0.2.0 -> 0.2.1)

Each guide is the before/after list of the release (Python shown; the other five SDKs change identically, spelled per the
host-ergonomics table of ``sdks/README.md``), re-titled for readers of the release instead of reviewers of the design: its
introduction, from "Companion to" to the first section, is replaced, and every section is kept. The
output depends only on the input file, so running it twice gives the same bytes. A guide of an earlier release is never
rewritten by a later one: each target has its own source, title and introduction.

    migration_guide.py                    write both guides
    migration_guide.py --target 0.2.1     write one guide (0.2.0 or 0.2.1)
    migration_guide.py --check            write nothing; exit 1 if a guide differs from what its list generates
"""

from __future__ import annotations

import sys
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
BLOB = "https://github.com/ish-harness/ish-harness/blob/main"
HOST_ERGONOMICS = f"{BLOB}/sdks/README.md#host-ergonomics-layer-the-only-allowed-differences"

INTRO_START = "Companion to [simple-agent-api.md]"

INTRO_020 = f"""0.2.0 replaces the client and request API of 0.1.8 with a surface of plain values: there is no `IshClient` and no
`ClientOptions`, an `Agent`, a `Tool` or a `Sandbox` is built from its members, tools are plain functions, and the request,
response and error types move to `types` and `errors`. There is no compatibility layer: every old name below is gone.

This guide maps the 0.1.8 Python API to the 0.2.0 surface. Python is shown; the other five SDKs
(TypeScript, Go, C#, Java and the Rust crate) change identically, spelled per the
[host-ergonomics table]({HOST_ERGONOMICS}). The numbered rules
are those of the [design document]({BLOB}/docs/design/simple-agent-api.md), and the
[tour]({BLOB}/docs/design/simple-api-tour.md) writes one program per language that uses every new symbol.

Sections 1–4 describe the main changes. Sections 5 and 6 map old classes and operations to their new homes. Async forms follow the blocking forms. Signatures below use Python spelling.

"""

INTRO_021 = f"""0.2.1 builds every handle a caller constructs directly when it is constructed, changes the construction call of Go, Rust and Java, makes
`storage_directory()` a method in Python and TypeScript, replaces seven request options by `compaction` and `compaction_ceiling`, types the
usage, message, warning and stop-reason fields of a run, returns a result (not an error) for a cancelled agent run, and replaces `AcpServer`
by `Agent.serve_acp()`, `Agent.serve_http()` and `AgentSession`. It also makes `McpClient.call_tool` return a record (`text`, `parts`)
instead of a string, counts compaction, failed attempts, subagents and background jobs in a run's usage and budgets (`AsyncJob.usage`,
`DelegationState.usage_scope`), adds `StreamEvent.attempt` and the `stream_retry` event (attempts counted from 1), adds the error codes
`job_not_ended` and `chunk_refused`, refuses HTTP requests from browser pages of other sites and the legacy MCP `sse` transport, and moves
the bundled Linux libraries from OpenSSL to rustls. There is no compatibility layer: every old name below is gone.

This guide maps the 0.2.0 Python API to the 0.2.1 surface. Python is shown; the other five SDKs
(TypeScript, Go, C#, Java and the Rust crate) change identically, spelled per the
[host-ergonomics table]({HOST_ERGONOMICS}). The [0.2.0 guide](MIGRATING-0.2.md) maps 0.1.8 to 0.2.0.

Read "Upgrading from 0.2.0" first: what behaves differently, what happens to your data and how to go back. The summary then lists every change of the API. Section 2 shows the construction call of each language. Section 5 lists every method of each class that changes, and section 6 the operations that are removed. Section 7 names every other declaration of the six SDKs that is gone or changed. Async forms follow the blocking forms. Signatures below use Python spelling.

"""


@dataclass(frozen=True)
class Target:
    version: str
    source: Path
    target: Path
    title: str  # the title line of the design document
    new_title: str
    intro: str
    proposed_column: str  # the "After" header of the design document


TARGETS = {
    "0.2.0": Target("0.2.0", ROOT / "docs/design/simple-api-before-after.md", ROOT / "MIGRATING-0.2.md",
                    "# Before and after: every public symbol (Python)", "# Migrating from 0.1.8 to 0.2.0", INTRO_020, "After (proposed)"),
    "0.2.1": Target("0.2.1", ROOT / "docs/design/0.2.1-before-after.md", ROOT / "MIGRATING-0.2.1.md",
                    "# Before and after: every public change of 0.2.1 (Python)", "# Migrating from 0.2.0 to 0.2.1", INTRO_021, "After (proposed)"),
}


def render(source: str, target: Target = TARGETS["0.2.0"]) -> str:
    start = source.index(INTRO_START)
    end = source.index("\n## ", start) + 1
    text = source[:start].replace(target.title, target.new_title, 1) + target.intro + source[end:]
    text = text.replace("| Proposed |", f"| {target.version} |").replace(target.proposed_column, f"After ({target.version})")
    for name in ("simple-agent-api.md", "simple-api-required-audit.md", "simple-api-tour.md", "simple-api-before-after.md"):
        text = text.replace(f"]({name}", f"]({BLOB}/docs/design/{name}")
    text = text.replace("](../", f"]({BLOB}/docs/")  # the guide is at the root, the design document two folders down
    return text if text.endswith("\n") else text + "\n"


def main(argv: list[str]) -> int:
    chosen = list(TARGETS)
    if "--target" in argv:
        version = argv[argv.index("--target") + 1]
        if version not in TARGETS:
            print(f"unknown target {version!r}; the targets are {', '.join(TARGETS)}")
            return 2
        chosen = [version]
    failed = False
    for version in chosen:
        target = TARGETS[version]
        text = render(target.source.read_text(encoding="utf-8"), target)
        if "--check" in argv:
            if not target.target.exists() or target.target.read_text(encoding="utf-8") != text:
                print(f"FAIL: {target.target.name} differs from {target.source.relative_to(ROOT)}; run sdks/generator/migration_guide.py")
                failed = True
            else:
                print(f"PASS: {target.target.name} is generated from {target.source.relative_to(ROOT)}")
            continue
        target.target.write_text(text, encoding="utf-8", newline="\n")
        print(f"wrote {target.target.relative_to(ROOT)} ({len(text.splitlines())} lines)")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
