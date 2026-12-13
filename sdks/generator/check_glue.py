#!/usr/bin/env python3
"""Glue gate for the generated Go, C#, Java and TypeScript SDKs.

Scanned: Go ish/ and native/, C# ish/ and native/, every Java package (recursively, ffi/ and generated/
included), and the TypeScript module (src/index.ts, src/ops_gen.ts, src/generated/ and src/glue/); only the hand-written
kernels (kernel directories, sdks/typescript/src/kernel.ts) are skipped. Every scanned SDK source file is either
  * schema-derived: a 1:1 rendering of Rust artefacts (operation schemas, host callbacks, facades, ish.h). These may
    only marshal and call the kernel: no sockets, threads, clocks, regular expressions, file or process I/O; or
  * glue: hand-authored behaviour templates that cannot live in Rust (socket adapters, async bridges, the agent-run
    adapter, the stdio loop). Each glue file is declared in glue.json with a purpose and a line budget on its emitted
    non-blank, non-comment lines. An undeclared glue file, a budget overrun, or a banned primitive in a
    schema-derived file fails the gate. Raising a budget is a reviewed change to glue.json.

Two rules apply to every scanned file, declared glue included (ALWAYS_BANNED): portable decisions never belong in host
glue, whatever the file's purpose. Retry/backoff loops, regular expressions and path traversal or normalisation checks
belong in Rust; HTTP status-code decisions are allowed only in a glue file declared "http_adapter": true, where the host
writes the status Rust chose. Python glue may also never classify a failure by its message text (`'x' in str(error)`,
`str(error) == ...`): Rust gives stable error codes for that.

Python (sdks/python/src/ish, every module but the hand-written `_kernel.py` and the operation table `_ops_gen.py`) is
generated per module from targets/python_spec and targets/python_templates; a module mixes schema-derived code and glue
blocks, so the generator wraps each glue block in `# glue:begin <name>` / `# glue:end` markers. glue.json's "python"
section budgets the glue lines of each emitted module; the lines outside the markers are schema-derived and are scanned
with the Python primitives in targets/python_rules.py (import statements are not behaviour and are not scanned).

Usage: check_glue.py [--update-budgets]   (--update-budgets rewrites budgets to the current counts; review the diff)
"""

from __future__ import annotations

import ast
import json
import re
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent / "targets"))
import python_rules  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
MANIFEST = Path(__file__).resolve().parent / "glue.json"
SOURCES = {
    "go": (ROOT / "sdks/go", ("ish/*.go", "native/*.go")),
    "csharp": (ROOT / "sdks/csharp", ("ish/*.cs", "native/*.cs")),
    # Recursive: ffi/ (the FFM layer and the library locator) and generated/ are scanned like the top-level files.
    "java": (ROOT / "sdks/java/src/main/java/io/github/ishharness", ("**/*.java",)),
    # src/kernel.ts (the koffi kernel) is not matched: it is capped by check_generated.py instead.
    "typescript": (ROOT / "sdks/typescript/src", ("index.ts", "ops_gen.ts", "generated/*.ts", "glue/*.ts")),
}
# Primitives that mean behaviour beyond marshalling. Allowed only in declared glue files. Unit types such as
# time.Duration, TimeSpan and java.time.Duration are conversions, not clocks, so only clock and timer calls are banned.
BANNED = {
    "go": [r'"net(/http)?"', r'"os/exec"', r'"regexp"', r"\btime\.(Now|Sleep|After|AfterFunc|NewTimer|NewTicker|Tick|Since|Until)\b", r'"bufio"', r"\bgo func\(", r'"io/ioutil"', r'"os"'],
    "csharp": [r"\bSystem\.Net\b", r"\bnew Thread\(", r"\bRegex\b", r"\bFile\.", r"\bProcess\.", r"\bThread\.Sleep\b",
               r"\bTask\.Delay\b", r"\bDateTime(Offset)?\.(Now|UtcNow)\b", r"\bStopwatch\b"],
    "java": [r"\bjava\.net\b", r"\bcom\.sun\.net\b", r"\bnew Thread\(", r"\bjava\.util\.regex\b", r"\bPattern\.compile\b",
             r"\bjava\.nio\.file\b", r"\bProcessBuilder\b", r"\bThread\.sleep\b", r"\bSystem\.currentTimeMillis\b",
             r"\bInstant\.now\b"],
    # Node: I/O modules (a type-only import is not I/O), timers and clocks, workers, Promise construction and
    # combinators, AbortSignal plumbing, async iteration, process state, and HTTP response writes. These are the
    # host-adapter primitives; only declared glue modules may use them.
    "typescript": [r'(?m)^import\s+(?!type\b)[^;]*from\s+"node:(?!buffer")', r"\bset(Timeout|Interval|Immediate)\(",
                   r"\bDate\.now\(", r"\bnew Date\(", r"\bperformance\.now\(", r"\bnew Worker\(", r"\bAtomics\.",
                   r"\bSharedArrayBuffer\b", r"\bnew Promise\b", r"\bPromise\.(race|all|allSettled|any)\(",
                   r"\baddEventListener\(", r"\bnew AbortController\(", r"\bfor await\b", r"\[Symbol\.asyncIterator\]",
                   r"\basync\s*\*", r"\bprocess\.(env|exit|argv|cwd|on)\b", r"\brequire\(", r"\bkoffi\b",
                   r"\.setHeader\(|\.writeHead\(|\bstatusCode\s*="],
}
# Banned everywhere, declared glue files included.
_RETRY = (r"\b(for|while)\b[^\n]*\b(retr(y|ies)|backoff|attempts?)\w*\b",
          r"\b(retr(y|ies)|backoff|attempts?)\w*\s*(\+\+|--|\+=|-=|\*=)", r"(\+\+|--)\s*(retr(y|ies)|backoff|attempts?)\w*\b")
ALWAYS_BANNED = {
    "go": [("retry/backoff loop", p) for p in _RETRY]
    + [("regular expression", r'"regexp"|\bregexp\.'),
       ("path traversal or normalisation", r'"\.\."|\bfilepath\.(Clean|Abs|Rel|EvalSymlinks)\b|\bpath\.Clean\b')],
    "csharp": [("retry/backoff loop", p) for p in _RETRY]
    + [("regular expression", r"\bRegex\b|System\.Text\.RegularExpressions"),
       ("path traversal or normalisation", r'"\.\."|\bPath\.GetFullPath\b|\bPath\.GetRelativePath\b')],
    "java": [("retry/backoff loop", p) for p in _RETRY]
    + [("regular expression", r"\bjava\.util\.regex\b|\bPattern\.compile\b|\.(matches|replaceAll|replaceFirst)\(\s*\""),
       ("path traversal or normalisation", r'"\.\."|\.normalize\(\)|\.toRealPath\(|\.getCanonicalPath\(')],
    "typescript": [("retry/backoff loop", p) for p in _RETRY]
    + [("regular expression", r"\bnew RegExp\b|\bRegExp\(|/[dgimsuy]*\.(test|exec)\(|\.(match|matchAll|replace|replaceAll|split|search)\(\s*/[^/*]"),
       ("path traversal or normalisation", r'"\.\."|\bpath\.(normalize|resolve|relative)\(|\brealpath(Sync)?\(')],
}
# Status-code decisions are the HTTP adapter's alone (it writes the status Rust chose); banned in every other file.
STATUS_DECISION = {
    "go": r"\bhttp\.Status[A-Z]\w+|\b[sS]tatus\w*\s*(==|!=|<=|>=|<|>)\s*[1-5]\d\d\b",
    "csharp": r"\bHttpStatusCode\b|\bStatusCodes\.|\b[sS]tatus\w*\s*(==|!=|<=|>=|<|>)\s*[1-5]\d\d\b",
    "java": r"\bHttpURLConnection\.HTTP_|\bHttpStatus\b|\b[sS]tatus\w*\s*(\(\))?\s*(==|!=|<=|>=|<|>)\s*[1-5]\d\d\b",
    "typescript": r"\b[sS]tatus\w*\s*(===?|!==?|<=|>=|<|>)\s*[1-5]\d\d\b|\bstatusCode\s*(===?|!==?)",
}
# The one counting rule of every SDK gate (this file, check_generated.py's kernel cap and
# sdks/conformance/check_sdk_size_budget.py): a counted line is a non-blank line that is not a comment or documentation:
# line and block comment lines (doc comments included) and Python docstrings, which are Python's doc comments.
COMMENT = {"go": ("//", "/*", "*"), "csharp": ("//", "/*", "*", "///"), "java": ("//", "/*", "*"), "typescript": ("//", "/*", "*"),
           "python": ("#",)}


def docstring_lines(text: str) -> set[int]:
    """Line numbers (0-based) of the docstrings of a Python module, its classes and functions."""
    try:
        tree = ast.parse(text)
    except SyntaxError:
        return set()
    found: set[int] = set()
    for node in ast.walk(tree):
        if isinstance(node, (ast.Module, ast.ClassDef, ast.FunctionDef, ast.AsyncFunctionDef)) and node.body:
            first = node.body[0]
            if isinstance(first, ast.Expr) and isinstance(first.value, ast.Constant) and isinstance(first.value.value, str):
                found.update(range(first.lineno - 1, first.end_lineno))
    return found


# A Go, C# or Java glue file may embed schema-derived code (one typed method per operation, generated call forms) between
# these markers: those lines are schema-derived, not glue, and are not counted against the file's budget.
DERIVED_BEGIN, DERIVED_END = "// schema-derived:begin", "// schema-derived:end"


def derived_lines(text: str) -> set[int]:
    out, inside = set(), False
    for n, line in enumerate(text.splitlines()):
        if line.strip() == DERIVED_BEGIN:
            inside = True
        elif line.strip() == DERIVED_END:
            inside = False
        if inside or line.strip() == DERIVED_END:
            out.add(n)
    return out


def counted(text: str, lang: str) -> list[tuple[int, str]]:
    """(0-based line number, line) of every counted line of a source text in lang."""
    skip = docstring_lines(text) if lang == "python" else derived_lines(text)
    return [(n, line) for n, line in enumerate(text.splitlines())
            if line.strip() and not line.strip().startswith(COMMENT[lang]) and n not in skip]


def code_lines(path: Path, lang: str) -> list[str]:
    return [line.strip() for _, line in counted(path.read_text(encoding="utf-8"), lang)]


# Kernel files that sit next to generated code (the Java kernel shares the SDK package).
KERNEL_FILES = {"java": {"Kernel.java", "Cancellation.java"}}


def files(lang: str) -> list[Path]:
    base, patterns = SOURCES[lang]
    found = sorted({p for pattern in patterns for p in base.glob(pattern)})
    return [p for p in found if "kernel" not in p.relative_to(base).parts
            and p.relative_to(base).as_posix() not in KERNEL_FILES.get(lang, set())]


def always_banned(lang: str, rel: str, lines: list[str], http_adapter: bool) -> list[str]:
    """Findings of the rules that apply to every file, glue included."""
    text = "\n".join(lines)
    found = []
    for what, pattern in ALWAYS_BANNED[lang]:
        match = re.search(pattern, text)
        if match:
            found.append(f"{lang}: {rel} contains a {what} ({match.group(0)!r}); this is portable behaviour: it belongs in Rust, "
                         "not in host glue, and no glue.json entry can allow it")
    if not http_adapter:
        match = re.search(STATUS_DECISION[lang], text)
        if match:
            found.append(f"{lang}: {rel} decides on an HTTP status ({match.group(0)!r}) outside an HTTP adapter; only a glue file "
                         'declared "http_adapter": true may handle statuses (it writes the status Rust chose)')
    return found


PYTHON = "sdks/python/src/ish"  # under ROOT, resolved per run so tests can point ROOT at a fixture tree
PYTHON_HAND_WRITTEN = {"_kernel.py", "_ops_gen.py"}


def python_split(text: str) -> tuple[dict[str, list[str]], list[str]]:
    """(glue code lines per block name, schema-derived code lines) of one generated Python module."""
    glue: dict[str, list[str]] = {}
    derived: list[str] = []
    current = None
    code = dict(counted(text, "python"))
    for n, line in enumerate(text.splitlines()):
        stripped = line.strip()
        if stripped.startswith(python_rules.GLUE_BEGIN):
            current = stripped[len(python_rules.GLUE_BEGIN):]
            glue[current] = []
        elif stripped == python_rules.GLUE_END:
            current = None
        elif n in code:
            (glue[current] if current is not None else derived).append(line)
    return glue, derived


def check_python(glue: dict, update: bool, problems: list[str]) -> str:
    emitted = {p.relative_to(ROOT).as_posix(): p for p in sorted((ROOT / PYTHON).rglob("*.py"))
               if p.name not in PYTHON_HAND_WRITTEN and "__pycache__" not in p.parts}
    for declared in glue:
        if declared not in emitted:
            problems.append(f"python: glue.json declares {declared}, which the generator no longer emits")
    glue_lines = derived_lines = 0
    for rel, path in emitted.items():
        text = path.read_text(encoding="utf-8")
        blocks, derived = python_split(text)
        entry = glue.get(rel)
        for what, hit in python_rules.always_banned_hits(text, bool(entry and entry.get("http_adapter"))):
            problems.append(f"python: {rel} contains a {what} ({hit!r}); this is portable behaviour: it belongs in Rust, "
                            "not in host glue, and no glue.json entry can allow it")
        count = sum(len(lines) for lines in blocks.values())
        if blocks and entry is None:
            problems.append(f"python: {rel} has {count} glue lines in {len(blocks)} blocks but no glue.json entry")
        elif entry is not None:
            if update:
                entry["budget"] = count
            elif count > entry["budget"]:
                problems.append(f"python: glue in {rel} has {count} lines, budget {entry['budget']} ({entry['purpose']}); "
                                "move behaviour into Rust or raise the budget in a reviewed change")
        glue_lines += count
        derived_lines += len(derived)
        hits = python_rules.banned_hits("\n".join(derived))
        if hits:
            problems.append(f"python: schema-derived code in {rel} uses {hits[0]!r}; only glue blocks may do I/O, threading, "
                            "timing, introspection or parsing (move it into a declared glue block, or into Rust)")
    budget = sum(entry["budget"] for entry in glue.values())
    return (f"python: glue {glue_lines}/{budget} lines in {len(glue)} files; schema-derived {derived_lines} lines "
            f"in {len(emitted)} files")


def glue_lines(lang: str) -> int:
    """Counted lines of the declared glue of one SDK, as this gate counts them (Python: the glue blocks)."""
    if lang == "python":
        return sum(len(lines) for p in sorted((ROOT / PYTHON).rglob("*.py"))
                   if p.name not in PYTHON_HAND_WRITTEN and "__pycache__" not in p.parts
                   for lines in python_split(p.read_text(encoding="utf-8"))[0].values())
    declared = json.loads(MANIFEST.read_text()).get(lang, {})
    return sum(len(code_lines(p, lang)) for p in files(lang) if p.relative_to(ROOT).as_posix() in declared)


def main(argv: list[str]) -> int:
    update = "--update-budgets" in argv
    manifest = json.loads(MANIFEST.read_text())
    problems: list[str] = []
    summary = []
    summary.append(check_python(manifest.setdefault("python", {}), update, problems))
    for lang in SOURCES:
        glue = manifest.get(lang, {})
        emitted = {p.relative_to(ROOT).as_posix(): p for p in files(lang)}
        for declared in glue:
            if declared not in emitted:
                problems.append(f"{lang}: glue.json declares {declared}, which the generator no longer emits")
        glue_lines = 0
        derived_lines = 0
        for rel, path in emitted.items():
            lines = code_lines(path, lang)
            problems.extend(always_banned(lang, rel, lines, bool(glue.get(rel, {}).get("http_adapter"))))
            if rel in glue:
                entry = glue[rel]
                if update:
                    entry["budget"] = len(lines)
                elif len(lines) > entry["budget"]:
                    problems.append(f"{lang}: glue file {rel} has {len(lines)} lines, budget {entry['budget']} "
                                    f"({entry['purpose']}); move behaviour into Rust or raise the budget in a reviewed change")
                glue_lines += len(lines)
                continue
            derived_lines += len(lines)
            text = "\n".join(lines)
            for pattern in BANNED[lang]:
                match = re.search(pattern, text)
                if match:
                    problems.append(f"{lang}: schema-derived file {rel} uses {match.group(0)!r}; only declared glue files "
                                    "may do I/O, threading, timing or parsing (declare it in glue.json with a purpose, "
                                    "or move the behaviour into Rust)")
                    break
        budget = sum(entry["budget"] for entry in glue.values())
        summary.append(f"{lang}: glue {glue_lines}/{budget} lines in {len(glue)} files; schema-derived {derived_lines} lines "
                       f"in {len(emitted) - len(glue)} files")
    if update:
        MANIFEST.write_text(json.dumps(manifest, indent=2) + "\n")
        print("glue.json budgets updated; review the diff")
    for line in summary:
        print(line)
    if problems:
        print("Glue gate failed:", file=sys.stderr)
        for problem in problems:
            print(f"- {problem}", file=sys.stderr)
        return 1
    print("Glue gate passed: every non-kernel SDK file is schema-derived or a declared, budgeted glue file")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
