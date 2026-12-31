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
    "java": ("io/github/ishharness/Operations.java",),
    "rust": ("operations.rs",),
}
# The call forms: the functions of each SDK that send the operation named in their argument to Rust. A name that is an argument of
# one of these is called; a name anywhere else (a constant nobody passes on, an error message, a docstring, a type) is not.
# Only the SDK's own helpers, by the whole name they are called with: `x.call` of some other object is none of them.
CALL_FORMS = {
    "python": r"call|call_async|call_host|call_host_async|open_operation|agent_operation|agent_operation_async|native_call|run_call"
              r"|session\.spawn|Pulls",
    "typescript": r"callOp|callOpAsync|callWithHandlers|callWithHandlersAsync|core\(\)\.call|core\(\)\.callAsync"
                  r"|this\.native\.ish_ffi_call|loadNative\(\)\.ish_ffi_call|pumped\.take|pumped\.takeAsync|Pulls|makeCall|streamOf",
    "go": r"core\.Call|core\.CallCause|core\.CallHandlers|core\.CallCancellable|core\.CallRouted|core\.NewPulls"
          r"|core\.RunEntryAs|openStream",
    "csharp": r"Core\.Call|Core\.HandlersPayload|Runtime\.NativeCall|Runtime\.RunEntryAsync|Prepared|Pulls",
    "java": r"Ish\.call|Calls\.run|Calls\.start|Calls\.envelope|PullQueue",
    "rust": r"crate::runtime::native_call|crate::runtime::call_cancellable|crate::runtime::run_handlers|native_call|Pulls::new"
            r"|run_entry_call|spawn_entry",
}
# A helper called by its bare name only where it is declared: (the files, the name).
LOCAL_FORMS = {"go": ("internal/core/", "Call"), "java": ("io/github/ishharness/Ish.java", "call")}
# A method of the Java classes that sends the operation given as its first parameter, by the call that does so.
JAVA_WRAPPER = re.compile(r"\b(perform\d+)\(String operation\b(.*?)\n  }", re.S)
# Operations an SDK reaches through a native entry that does not take their name, by the call of that entry: the host stream
# command's opening actions (`agent.stream.open`), the host rule that plans a registration (`mcp.server.register`) and the handle
# cell's close and finalizer commands (`handle.close`, `handle.release`; the Rust SDK closes in the core). `agent.run` has its
# entry name in runtime.json (`entry_names`).
OPENING = r"""\baction["']?\s*[:=,]\s*["'](?:start|open)["']"""


def _command(action: str) -> str:
    """The call of a handle cell's command `action`, in the forms the SDKs write it."""
    return (rf"""\b(?:command|_native|handleCall|askHandle\[\w+\]|action)\((?:\w+,\s*)?["']{action}["']"""
            rf"""|\b(?:Send|Call)\(new\s*\{{\s*action\s*=\s*["']{action}["']""")


# The stream is opened by a `HostStream` command whose own action is the opening one: written in the call, or bound to the value
# that the same function then passes to it.
STREAM_OPEN = re.compile(
    rf"""(?:["']HostStream["']\s*,\s*|\bPulls\.Cursor\()(?:[&\w.:!]+\()*\s*(?:new\s*)?\{{\s*["']?{OPENING}"""
    rf"""|(?:\b(?P<bound>\w+)(?:\s*,\s*\w+)?\s*:?=\s*[\w.]+\(map\[string\]any\{{\s*"{OPENING}|\b(?P<put>\w+)\.put\("action",\s*"(?:start|open)"\))"""
    rf"""(?:(?!\n {{0,2}}\}})[\s\S]){{0,450}}?["']HostStream["']\s*,\s*(?:\[\]byte|Wire\.text)\((?:(?P=bound)|(?P=put))\)""")
THROUGH_AN_ENTRY = {
    "agent.stream.open": STREAM_OPEN,
    "mcp.server.register": re.compile(r"""(?i:union\w*)(?:\[\w+\])?\(\s*(?:\w+\(\),\s*)?["']HostMcpRegister["']"""),
    "handle.close": re.compile(_command("close_native") + r"""|\bish_core::ffi::close_held\("""),
    "handle.release": re.compile(_command("dispose_native")),
}
# The code that may call an operation: for Go also the internal packages beside `ish`, where the handle's close is.
CODE_SOURCES = {**SOURCES, "go": ("sdks/go", "*.go")}
# Comments are matched to be dropped; the groups are the literals.
TOKENS = re.compile(r"""//[^\n]*|/\*.*?\*/|("(?:\\.|[^"\\\n])*")|(`[^`]*`)|('(?:\\[^'\n]*|[^'\\\n])')""", re.S)
SCRIPT_TOKENS = re.compile(r"""//[^\n]*|/\*.*?\*/|("(?:\\.|[^"\\\n])*")|(`[^`]*`)|('(?:\\.|[^'\\\n])*')""", re.S)
PYTHON_TOKENS = re.compile(r"""\#[^\n]*|(\"\"\"(?:\\.|.)*?\"\"\"|'''(?:\\.|.)*?''')|("(?:\\.|[^"\\\n])*")|('(?:\\.|[^'\\\n])*')""", re.S)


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
        text = path.read_text(encoding="utf-8", errors="ignore")
        names |= {m.group(1) for m in LITERAL.finditer(text) if m.group(1).split(".")[0] in namespaces}
        names |= {op for op in entry_names() if spells_entry(text, op)}
    return names


def _blanked(sdk: str, source: str) -> tuple[str, list[tuple[int, int, str]]]:
    """`source` with comments and literals blanked (same offsets), and the literals as (start, end, value)."""
    tokens = {"python": PYTHON_TOKENS, "typescript": SCRIPT_TOKENS}.get(sdk, TOKENS)
    literals: list[tuple[int, int, str]] = []

    def blank(match: re.Match[str]) -> str:
        found = next((group for group in match.groups() if group), None)
        if found:
            literals.append((match.start(), match.end(), found[1:-1]))
        return re.sub(r"[^\n]", " ", match.group(0))

    return tokens.sub(blank, source), literals


def _callee(code: str, start: int, end: int) -> str:
    """What is called with the expression at `start`..`end` of blanked code as a whole argument ("" when it is not one)."""
    if code[end:end + 400].lstrip()[:1] not in (",", ")"):
        return ""
    before = code[max(0, start - 4000):start].rstrip()
    if before[-1:] not in ("(", ","):
        return ""
    depth, at = 0, len(before) - 1
    while at >= 0:
        if before[at] in ")]}":
            depth += 1
        elif before[at] in "([{":
            if not depth:
                break
            depth -= 1
        at -= 1
    if at < 0 or before[at] != "(":
        return ""
    head = before[max(0, at - 400):at].rstrip()
    while head[-1:] in (">", "]"):  # type arguments
        closing = head[-1]
        opening, depth, at = {">": "<", "]": "["}[closing], 0, len(head) - 1
        while at >= 0:
            depth += (head[at] == closing) - (head[at] == opening)
            if not depth:
                break
            at -= 1
        head = head[:max(at, 0)].rstrip().removesuffix("::")
    name = re.search(r"(?:[\w.:]|\(\))+=?$", head)
    return name.group(0) if name else ""


def _is_form(sdk: str, callee: str, wrappers: set[str], path: str = "") -> bool:
    """True when `callee`, called in the file `path`, is one of the SDK's call forms."""
    files, local = LOCAL_FORMS.get(sdk, ("", ""))
    if callee in wrappers or (local and callee == local and path.startswith(files)):
        return True
    return re.fullmatch(CALL_FORMS[sdk], callee) is not None


def _qualifiers(sdk: str, declared_in: Path) -> set[str]:
    """What a constant of the file `declared_in` is qualified with from another file."""
    stem = declared_in.name.split(".")[0]
    if sdk == "rust":
        return {f"crate::{stem}::"}
    return {f"{declared_in.parent.name if sdk == 'go' else stem}."}


def _names_constant(sdk: str, qualifier: str, used_in: Path, declared_in: Path) -> bool:
    """True when the name, so qualified in `used_in`, is the constant that `declared_in` declares (a Go package is its folder)."""
    if qualifier:
        return qualifier in _qualifiers(sdk, declared_in)
    return used_in == declared_in or (sdk == "go" and used_in.parent == declared_in.parent)


def code_files(sdk: str) -> list[tuple[Path, str]]:
    """(path under the root, text) of the SDK's code: its tests and build output aside."""
    root, pattern = CODE_SOURCES[sdk]
    found = []
    for path in sorted((ROOT / root).rglob(pattern)):
        relative = path.relative_to(ROOT / root)
        if path.is_file() and not EXCLUDED_PARTS & set(relative.parts) and not path.stem.endswith(("_test", "_tests")):
            found.append((relative, path.read_text(encoding="utf-8", errors="ignore")))
    return found


def called_by_code(sdk: str) -> set[str]:
    """The operations the SDK's code calls outside its uncalled layer and its tests: named in an argument of one of its call
    forms (the name itself, or a constant that holds it), or through the call of the native entry that stands for it."""
    files = code_files(sdk)
    operations = set(json.loads(MANIFEST.read_text(encoding="utf-8"))["operations"])
    entries = {entry: op for op, entry in entry_names().items()}
    blanked = {relative: _blanked(sdk, source) for relative, source in files}
    constants: dict[str, list[tuple[Path, str]]] = {}
    wrappers: set[str] = set()
    for relative, (code, literals) in blanked.items():
        for start, _, value in literals:
            declared = re.search(r"(\w+)\s*(?::\s*&(?:'static\s+)?str\s*)?=\s*$", code[max(0, start - 200):start])
            if value in operations and declared:
                constants.setdefault(declared.group(1), []).append((relative, value))
        if sdk == "java":
            wrappers |= {name for name, body in JAVA_WRAPPER.findall(code)
                         if any(_is_form(sdk, _callee(body, m.start(), m.end()), set()) for m in re.finditer(r"\boperation\b", body))}
    called: set[str] = set()
    opened: list[str] = []
    for relative, source in files:
        if relative.as_posix() in UNCALLED[sdk]:
            continue
        code, literals = blanked[relative]
        for start, end, value in literals:
            name = entries.get(value, value)
            if name in operations and _is_form(sdk, _callee(code, start, end), wrappers, relative.as_posix()):
                called.add(name)
        for match in re.finditer(r"\w+", code) if constants else ():
            if match.group(0) not in constants:
                continue
            start = match.start()  # widened over what qualifies the constant (`_ops.`, `crate::ops::`)
            while start and (code[start - 1].isalnum() or code[start - 1] in "_.:"):
                start -= 1
            if _is_form(sdk, _callee(code, start, match.end()), wrappers, relative.as_posix()):
                qualifier = code[start:match.start()]
                called |= {value for declared_in, value in constants[match.group(0)]
                           if _names_constant(sdk, qualifier, relative, declared_in)}
        # For the entry forms the literals stay and the comments go.
        tokens = {"python": PYTHON_TOKENS, "typescript": SCRIPT_TOKENS}.get(sdk, TOKENS)
        opened.append(tokens.sub(lambda match: " " if not any(match.groups()) or match.group(0).startswith(('"""', "'''")) else match.group(0), source))
    return called | {op for op, caller in THROUGH_AN_ENTRY.items() if any(caller.search(text) for text in opened)}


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


def required_operations(sdk: str) -> set[str]:
    """The operations `sdk` is meant to call, read from the description: the public ones; those the methods and creators of the
    public classes call and their functions register (the emitters write no internal class's and no internal method); the
    finalizers' release; and the runtime's own calls (`runtime_operations`, with those of a host whose compiler checks no types).
    No SDK of its kind calls any other operation."""
    description = json.loads(DESCRIPTION.read_text(encoding="utf-8"))
    runtime = description["runtime"]
    required = {op for op, spec in description["operations"].items() if spec["public"]}
    required |= {runtime["finalizers"]["operation"], *runtime["runtime_operations"]["operations"]}
    unchecked = runtime["runtime_operations"]["unchecked_types"]
    if sdk in unchecked["sdks"]:
        required |= set(unchecked["operations"])
    for noun in description["classes"].values():
        if noun["internal"]:
            continue
        required |= {(method.get("call") or {}).get("op") for method in noun["methods"]} | {(noun.get("creator") or {}).get("op")}
        required |= {param["registers"]["op"] for method in noun["methods"] for param in method["params"] if param.get("registers")}
    return required - {None}


def operation_problems() -> list[str]:
    """Problems with the operation set each SDK spells (empty when every SDK spells exactly the manifest)."""
    operations = set(json.loads(MANIFEST.read_text(encoding="utf-8"))["operations"])
    namespaces = {op.split(".")[0] for op in operations}
    described = json.loads(DESCRIPTION.read_text(encoding="utf-8"))["operations"]
    if set(described) != operations:
        return ["the description's operations differ from the manifest"]
    internal = {op for op, spec in described.items() if spec["internal"]}
    failures: list[str] = [f"{sdk}: the uncalled operation layer names {name}, which the SDK does not have"
                           for sdk, names in UNCALLED.items() for name in names if not (ROOT / CODE_SOURCES[sdk][0] / name).is_file()]
    unreached: dict[str, set[str]] = {}
    for sdk in SOURCES:
        names = spelled(sdk, namespaces)
        for name in sorted(names - operations):
            failures.append(f"{sdk}: spells operation '{name}', which is not in the Rust manifest")
        unreached[sdk] = operations - names
        for name in sorted(unreached[sdk] - internal):
            failures.append(f"{sdk}: operation '{name}' is in the manifest, is not internal and is not spelled by the SDK")
        required, called = required_operations(sdk), called_by_code(sdk)
        for name in sorted(required - called):
            failures.append(f"{sdk}: operation '{name}' is called by no code outside the uncalled operation layer")
        for name in sorted(called - required):
            failures.append(f"{sdk}: operation '{name}' is called, but the description says this SDK does not call it")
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
