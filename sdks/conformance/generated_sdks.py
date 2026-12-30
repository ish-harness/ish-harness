#!/usr/bin/env python3
"""Shared evidence for the generated SDKs.

All six SDKs (sdks/python, sdks/typescript, sdks/go, sdks/csharp, sdks/java and the crate crates/ish-harness) are produced by
sdks/generator from the Rust-owned description and contain no hand-written line. "Generated" is not taken on trust: wrapper-only,
signature parity, the public API inventory and the size cap apply to every SDK. ``verify()`` adds:

1. sdks/generator/check_generated.py passes (the generators run and the committed README equals the generator output, no
   source file the generator does not write, the loader and native-binding files spell no operation name), and
2. each SDK's generated sources spell exactly the Rust ABI manifest's operations (no missing, no extra, the same
   unreached internal operations everywhere): the per-SDK literal scan of check_sdk_ops_generated.py.

Gates call ``verify()`` and print ``SUMMARY`` so the retirement is visible in their output.
"""

from __future__ import annotations

import functools
import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CHECK_GENERATED = ROOT / "sdks/generator/check_generated.py"
MANIFEST = ROOT / "sdks/c/abi/operations.json"
DESCRIPTION = ROOT / "sdks/generator/describe/api.json"
EXCLUDED_PARTS = {"node_modules", "bin", "obj", "target", "dist", ".venv", "build", "cmd", "tests", "test", "__pycache__"}
# sdk -> (source root, glob)
SOURCES = {
    "python": ("sdks/python/src/ish", "*.py"),
    "typescript": ("sdks/typescript/src", "*.ts"),
    "go": ("sdks/go/ish", "*.go"),
    "csharp": ("sdks/csharp/ish", "*.cs"),
    "java": ("sdks/java/src/main/java", "*.java"),
    "rust": ("crates/ish-harness/src", "*.rs"),
}
LITERAL = re.compile(r"""["'`]([a-z_0-9]+(?:\.[a-z_0-9]+)+)["'`]""")
RUNTIME = ROOT / "sdks/generator/describe/runtime.json"
# The typed layer of each SDK that no code calls, and the tables of names beside it (the TypeScript shapes, Go's constants). They
# spell every operation, so a name there is no sign that the SDK reaches the operation.
UNCALLED = {
    "python": ("_operations.py",),
    "typescript": ("operations.ts", "shapes.ts"),
    "go": ("ish/internal/ops/ops.go", "internal/core/ops.go"),
    "csharp": ("Operations.g.cs",),
    "java": ("Operations.java",),
    "rust": ("operations.rs",),
}
# Public operations an SDK reaches through a native entry that does not take their name, by what calls that entry: the host
# stream command's opening actions (`agent.stream.open`), and the handle cell's close, which the Rust SDK calls in the core
# (`handle.close`). `agent.run` has its entry name in runtime.json (`entry_names`).
THROUGH_AN_ENTRY = {
    "agent.stream.open": re.compile(r"""\baction["']?\s*[:=,]\s*["'](?:start|open)["']"""),
    "handle.close": re.compile(r"""["'`]close_native["'`]|\bish_core::ffi::close_held\("""),
}
# The code that may name an operation: for Go also the internal packages beside `ish`, where the handle's close is.
CODE_SOURCES = {**SOURCES, "go": ("sdks/go", "*.go")}
# Comments are matched to be dropped; the groups are the literals.
TOKENS = re.compile(r"""//[^\n]*|/\*.*?\*/|("(?:\\.|[^"\\\n])*")|(`[^`]*`)|('(?:\\[^'\n]*|[^'\\\n])')""", re.S)
SCRIPT_TOKENS = re.compile(r"""//[^\n]*|/\*.*?\*/|("(?:\\.|[^"\\\n])*")|(`[^`]*`)|('(?:\\.|[^'\\\n])*')""", re.S)
PYTHON_TOKENS = re.compile(r"""\#[^\n]*|(\"\"\"(?:\\.|.)*?\"\"\")|("(?:\\.|[^"\\\n])*")|('(?:\\.|[^'\\\n])*')""", re.S)


@functools.lru_cache(maxsize=1)
def entry_names() -> dict[str, str]:
    """operation -> the C entry point that stands for it, for the `entry_only` operations whose entry runtime.json names.

    An entry-only operation (`agent.run`) is not a plain `ish_ffi_call`: the SDK reaches it through the completion entry point
    that runtime.json's `agent` section declares (`agent.run` -> `ish_ffi_agent_run_completion_v2`), so that entry name spelled in
    a generated callable is the evidence that stands for the operation. Both the operation set (api.json `entry_only`) and the
    entry names (runtime.json) are data; nothing here is a name list.
    """
    entry_only = {op for op, spec in json.loads(DESCRIPTION.read_text(encoding="utf-8"))["operations"].items() if spec["entry_only"]}
    agent = json.loads(RUNTIME.read_text(encoding="utf-8"))["agent"]
    return {m["op"]: m["entry"] for m in agent.values() if isinstance(m, dict) and m.get("entry") and m.get("op") in entry_only}


def spells_entry(text: str, operation: str) -> bool:
    """True when `text` spells the operation's runtime.json entry point name as a string literal."""
    entry = entry_names().get(operation)
    return bool(entry) and any(f"{q}{entry}{q}" in text for q in ('"', "'", "`"))


def spelled(sdk: str, namespaces: set[str]) -> set[str]:
    root, pattern = SOURCES[sdk]
    names: set[str] = set()
    paths = [path for path in sorted((ROOT / root).rglob(pattern))
             if path.is_file() and not EXCLUDED_PARTS & set(path.relative_to(ROOT / root).parts)]
    if not paths:
        raise ValueError(f"{sdk}: no source files matching {root}/{pattern}")
    for path in paths:
        if EXCLUDED_PARTS & set(path.relative_to(ROOT / root).parts):
            continue
        text = path.read_text(encoding="utf-8", errors="ignore")
        names |= {m.group(1) for m in LITERAL.finditer(text) if m.group(1).split(".")[0] in namespaces}
        names |= {op for op in entry_names() if spells_entry(text, op)}
    return names
def named_by_code(sdk: str) -> set[str]:
    """The operations the SDK's code names outside its uncalled layer and its tests: as a text of its own, comments aside, or by
    what calls the native entry that stands for it."""
    root, pattern = CODE_SOURCES[sdk]
    tokens = {"python": PYTHON_TOKENS, "typescript": SCRIPT_TOKENS}.get(sdk, TOKENS)
    texts: set[str] = set()
    code: list[str] = []
    for path in sorted((ROOT / root).rglob(pattern)):
        relative = path.relative_to(ROOT / root)
        if not path.is_file() or EXCLUDED_PARTS & set(relative.parts) or relative.as_posix() in UNCALLED[sdk] or path.stem.endswith(("_test", "_tests")):
            continue
        source = path.read_text(encoding="utf-8", errors="ignore")
        texts |= {found[1:-1] for match in tokens.finditer(source) for found in match.groups() if found}
        code.append(tokens.sub(lambda match: match.group(0) if any(match.groups()) else " ", source))
    whole = "\n".join(code)
    through = {op for op, caller in THROUGH_AN_ENTRY.items() if caller.search(whole)}
    return texts | through | {op for op, entry in entry_names().items() if entry in texts}


SUMMARY = ("python, typescript, go, csharp, java and rust are generated SDKs: every file is generated, enforced by "
           "sdks/generator/check_generated.py (generated banner on every file, no operation names in the loader and native "
           "binding) and by operation tables equal to the Rust manifest (check_sdk_ops_generated.py)")


def verify() -> list[str]:
    """Return the problems that stop go/csharp/java from counting as covered (empty when covered)."""
    problems: list[str] = []
    completed = subprocess.run([sys.executable, str(CHECK_GENERATED)], cwd=ROOT, capture_output=True, text=True)
    if completed.returncode:
        problems.append("sdks/generator/check_generated.py failed:\n" + (completed.stdout + completed.stderr).strip())
    return [*problems, *operation_problems()]


def operation_problems() -> list[str]:
    """Problems with the operation set each SDK spells (empty when every SDK spells exactly the manifest)."""
    operations = set(json.loads(MANIFEST.read_text(encoding="utf-8"))["operations"])
    namespaces = {op.split(".")[0] for op in operations}
    described = json.loads(DESCRIPTION.read_text(encoding="utf-8"))["operations"]
    if set(described) != operations:
        return ["the description's operations differ from the manifest"]
    internal = {op for op, spec in described.items() if spec["internal"]}
    public = {op for op, spec in described.items() if spec["public"]}
    failures: list[str] = []
    unreached: dict[str, set[str]] = {}
    for sdk in SOURCES:
        names = spelled(sdk, namespaces)
        for name in sorted(names - operations):
            failures.append(f"{sdk}: spells operation '{name}', which is not in the Rust manifest")
        unreached[sdk] = operations - names
        for name in sorted(unreached[sdk] - internal):
            failures.append(f"{sdk}: operation '{name}' is in the manifest, is not internal and is not spelled by the SDK")
        for name in sorted(public - named_by_code(sdk)):
            failures.append(f"{sdk}: public operation '{name}' is named by no code outside the uncalled operation layer")
    if len({frozenset(v) for v in unreached.values()}) > 1:
        failures.append("the SDKs do not reach the same operations: " + "; ".join(f"{sdk} misses {len(v)}" for sdk, v in unreached.items()))
    return failures


def main() -> int:
    problems = verify()
    if problems:
        print("\n".join(f"- {problem}" for problem in problems), file=sys.stderr)
        return 1
    print(SUMMARY)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
