#!/usr/bin/env python3
"""Glue gate for the generated Go, C# and Java SDKs.

Scanned: Go ish/ and every package under internal/ (the runtime in core/, wire/ and inner/ as well as native/), C# ish/ and
native/, every Java package (recursively, ffi/ and generated/ included); only the hand-written
kernels (kernel directories) are skipped. TypeScript has no hand-written glue: check_generated.py counts its hand-written lines (0). Every scanned SDK source file is either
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

Python (sdks/python/src/ish, every module but the runtime `_kernel.py` and the native loader) is
generated per module by the emitters in sdks/generator/emit; a module mixes schema-derived code and glue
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

sys.path.insert(0, str(Path(__file__).resolve().parent))
from targets import native_library, python_rules  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
MANIFEST = Path(__file__).resolve().parent / "glue.json"
SOURCES = {
    # every package under internal/ is SDK code: the runtime (core, wire, inner) as much as the native layer
    "go": (ROOT / "sdks/go", ("ish/*.go", "internal/*/*.go")),
    "go-c": (ROOT / "sdks/go/internal/native", ("bridge.c", "bridge.h")),
    "csharp": (ROOT / "sdks/csharp", ("ish/*.cs", "native/*.cs")),
    # Recursive: ffi/ (the FFM layer and the library locator) and generated/ are scanned like the top-level files.
    "java": (ROOT / "sdks/java/src/main/java/io/github/ishharness", ("**/*.java",)),
    "typescript": (ROOT / "sdks/typescript/src", ("*.ts",)),
    "rust": (ROOT / "crates/ish-harness/src", ("*.rs",)),
}
# Primitives that mean behaviour beyond marshalling. Allowed only in declared glue files. Unit types such as
# time.Duration, TimeSpan and java.time.Duration are conversions, not clocks, so only clock and timer calls are banned.
BANNED = {
    "go": [r'"net(/http)?"', r'"os/exec"', r'"regexp"', r"\btime\.(Now|Sleep|After|AfterFunc|NewTimer|NewTicker|Tick|Since|Until)\b", r'"bufio"', r"\bgo func\(", r'"io/ioutil"'],
    "csharp": [r"\bSystem\.Net\b", r"\bnew Thread\(", r"\bRegex\b", r"\bProcess\.", r"\bThread\.Sleep\b",
               r"\bTask\.Delay\b", r"\bDateTime(Offset)?\.(Now|UtcNow)\b", r"\bStopwatch\b"],
    "java": [r"\bjava\.net\b", r"\bcom\.sun\.net\b", r"\bnew Thread\(", r"\bjava\.util\.regex\b", r"\bPattern\.compile\b",
             r"\bProcessBuilder\b", r"\bThread\.sleep\b", r"\bSystem\.currentTimeMillis\b",
             r"\bInstant\.now\b"],
    "typescript": [r"\bhttp\.request\b", r"\bhttps\.request\b", r"\bchild_process\b", r"\bsetInterval\b", r"\bsetTimeout\b", r"\bDate\.now\b", r"\bperformance\.now\b"],
    "rust": [r"\breqwest::", r"\bstd::process::Command\b", r"\bstd::time::(Instant|SystemTime)::now\b", r"\btokio::time::sleep\b", r"\bstd::thread::sleep\b", r"\bthread::sleep\b"],
    "go-c": [r"\b(?:sleep|usleep|nanosleep|clock_gettime|gettimeofday|time)\s*\(", r"\b(?:socket|connect|system|popen|fork|exec\w*|CreateProcess\w*)\s*\(",
             r"\b(?:regcomp|regexec)\s*\(", r"\b(?:abort|exit|perror|assert|snprintf|sprintf|fprintf|printf)\s*\("],
}
# FILE SYSTEM AND ENVIRONMENT. The one native-library lookup (targets/native_library.py: ISH_NATIVE_LIBRARY, the bundled copy, the system
# loader name; no public API passes a path) is the only thing in an SDK that touches the file system, and it is generated into ONE file per SDK (native_library.LOADER_FILES).
# FILESYSTEM names the primitives no SDK source may use; the loader file alone may use the LOADER_ALLOWED ones, for the capabilities
# native_library.LOADER_CAPABILITIES grants that SDK ("lookup": is-regular-file, the environment variable and the package
# root; "extract": Java and Go write the bundled copy (a jar entry, a go:embed file) to a content-addressed file because the system loader cannot open either,
# in a folder of the user's own: created owner-only, its owner and mode (Windows: owner and access list) and the file's sha256 checked
# before the file is loaded). Every language gets the
# same capabilities in the same shape; a primitive outside the list, or any of them in another file, fails the gate and no glue.json entry allows it.
FILESYSTEM = {
    "go": [r'"os"', r'\bos\.[A-Z]\w*', r'"io/fs"', r'"path/filepath"', r'"io/ioutil"', r'"embed"'],
    "csharp": [r"\bSystem\.IO\b", r"\b(FileInfo|DirectoryInfo|FileStream|StreamReader|StreamWriter|FileSystemInfo)\b", r"\bFile\.", r"\bDirectory\.",
               r"\bPath\.\w+", r"\bEnvironment\.(GetEnvironmentVariables?|SetEnvironmentVariable|CurrentDirectory|GetFolderPath)\b",
               r"\bAppContext\.BaseDirectory\b"],
    "java": [r"\bjava\.nio\.file\b", r"\bjava\.io\.File(InputStream|OutputStream|Reader|Writer)?\b", r"\bnew File(InputStream|OutputStream|Reader|Writer)?\(",
             r"\bRandomAccessFile\b", r"\bFile\.createTempFile\b", r"\bFiles\.\w+", r"\bSystem\.(getenv|setProperty)\b", r"\bjava\.io\.tmpdir\b",
             r"\.getCanonicalFile\(", r"\.class\.getResource(AsStream)?\("],
    "typescript": [r'from "(node:)?fs(/promises)?"', r"\brequire\(\s*[\"'](node:)?fs", r"\b(statSync|lstatSync|readFileSync|existsSync|readdirSync|openSync|"
                   r"writeFileSync|realpathSync|readlinkSync|mkdirSync|rmSync|unlinkSync|accessSync)\b",
                   r"\bprocess\.env\b", r"\bimport\.meta\.url\b", r"\bfileURLToPath\b", r'"node:path"|"node:os"|"node:url"'],
    "rust": [r"\bstd::fs\b", r"\bstd::env\b"],
    "go-c": [r"\b(?:getenv|secure_getenv|stat|lstat|access|realpath|fopen|opendir)\s*\("],
}
LOADER_ALLOWED = {
    "go": {"lookup": [r'"os"', r"\bos\.Stat\b"],
           "extract": [r'"path/filepath"', r"\bfilepath\.(Join|IsAbs)\b", r"\bos\.(TempDir|MkdirAll|CreateTemp|ReadFile|Rename|Remove|Lstat|FileInfo)\b"]},
    "csharp": {"lookup": [r"\bnew FileInfo\(", r"\bPath\.Combine\b", r"\bAppContext\.BaseDirectory\b"]},
    "java": {"lookup": [r"\bjava\.io\.File\b", r"\bnew File\(", r"\.getCanonicalFile\(", r"\.class\.getResource(AsStream)?\("],
             # the imports of the java.nio.file names the extraction uses, never the package as a whole (a fully qualified
             # java.nio.file use in code stays a finding)
             "extract": [r"(?<=^import )java\.nio\.file\.(FileSystems|Files|LinkOption|Path|StandardCopyOption|"
                         r"attribute\.(AclEntry|AclEntryFlag|AclEntryPermission|AclEntryType|AclFileAttributeView|FileAttribute|"
                         r"PosixFilePermissions?|UserPrincipal))(?=;)", r"\bFiles\.(createDirectories|isDirectory|isRegularFile|getAttribute|getPosixFilePermissions|getFileAttributeView|"
                         r"readAllBytes|createTempFile|write|move|deleteIfExists)\b", r"\bjava\.io\.tmpdir\b"]},
    "typescript": {"lookup": [r'from "node:fs"', r"\bstatSync\b", r"\bimport\.meta\.url\b", r"\bfileURLToPath\b",
                              r'"node:path"|"node:url"']},
    "python": {"lookup": [r"\bos\.path\.(isfile|join|dirname)\b", r"\b__file__\b"]},
}
# THE ENVIRONMENT. A lookup reads the variables its documentation names and no other: ISH_NATIVE_LIBRARY (native_library.ENV) in every
# SDK, and in an SDK that extracts its bundled copy the cache locations the package-root and cache-root texts of targets/native_library.py list (those
# texts are the README's "Library lookup" section, so a variable the loader reads is a variable the user is told about). ENVIRONMENT_READ
# is the one read of each language with the variable it names; a read is allowed inside a lookup function when that argument is a name of
# loader_environment(), written as a string literal or as a constant the file binds to ISH_NATIVE_LIBRARY. ENVIRONMENT_HANDED is the
# whole environment handed to the cache-folder rule (an extracting loader only); the names read from it are string literals of the same
# file, and environment_literals() holds every upper-case name literal of a loader file to the same list.
ENVIRONMENT_READ = {
    "go": r"\bos\.Getenv\(\s*([^()]*?)\s*\)",
    "csharp": r"\bEnvironment\.GetEnvironmentVariable\(\s*([^()]*?)\s*\)",
    "java": r"\bSystem\.getenv\(\s*([^()]+?)\s*\)",
    "typescript": r"\bprocess\.env\[\s*([^\[\]]*?)\s*\]",
    "python": r"\bos\.environ\.get\(\s*([^()]*?)\s*\)",
}
ENVIRONMENT_HANDED = {"go": r"\bos\.Getenv\b(?=\s*[,)])", "java": r"\bSystem\.getenv\(\s*\)"}
ENVIRONMENT_NAME = re.compile(r"""(["'])([A-Z][A-Z0-9_]+)\1""")


def loader_environment(lang: str) -> frozenset[str]:
    """The environment variables the documented lookup of `lang` reads, from the spec's own text (`~` is HOME)."""
    names = {native_library.ENV}
    if "extract" in LOADER_CAPABILITIES.get(lang, ()):
        documented = native_library.PACKAGE_ROOT[lang] + native_library.CACHE_ROOTS
        names.update(re.findall(r"`([A-Z][A-Z0-9_]+)`", documented))
        if "`~/" in documented:
            names.add("HOME")
    return frozenset(names)


def environment_constants(text: str) -> frozenset[str]:
    """The names `text` binds to the literal ISH_NATIVE_LIBRARY (`const Env = "ISH_NATIVE_LIBRARY"` and the like)."""
    return frozenset(m.group(1) for m in re.finditer(r"\b([A-Za-z_]\w*)\s*(?::\s*[\w.]+\s*)?=\s*[\"']" + re.escape(native_library.ENV) + r"[\"']", text))


def environment_literals(lang: str, text: str) -> list[str]:
    """The upper-case name literals of a loader file that the documented lookup does not read: a variable read through the handed
    environment, or by any spelling ENVIRONMENT_READ does not know, is named by such a literal."""
    allowed = loader_environment(lang)
    return sorted({m.group(0) for m in ENVIRONMENT_NAME.finditer(text) if m.group(2) not in allowed})
FILESYSTEM["python"] = [r"\bos\.(path|environ|getenv|stat|lstat|walk|scandir|listdir|remove|unlink|rename|replace|mkdir|makedirs|rmdir|chdir|getcwd|fspath|"
                        r"fsync)\b", r"\bpathlib\b", r"\b(shutil|tempfile)\b", r"(?<![\w.])(?<!def )open\(", r"\b__file__\b"]
LOADER_FILES = native_library.LOADER_FILES
LOADER_CAPABILITIES = native_library.LOADER_CAPABILITIES


LOADER_LOOKUP_FUNCTIONS = {
    "python": frozenset({"_must_be_file", "_bundled", "_same", "load_native"}),
    "typescript": frozenset({"isFile", "bundledLibrary", "sameFile", "loadNative"}),
    "go": frozenset({"mustBeFile", "CacheBase", "ExtractBytes", "ExtractBytesIn", "absolute", "under", "TemporaryBase", "privateFolder", "ownFolder",
                     "verified", "contentSum", "Private", "publish", "place", "bundled", "sameFile", "Load"}),
    "csharp": frozenset({"MustBeFile", "BundledCopy", "Load"}),
    "java": frozenset({"mustBeFile", "extract", "extractBytes", "extractBytesIn", "privateFolder", "uid", "owner", "probe", "ownedAndClosed",
                       "ownedAndLocked", "verified", "publish", "replaceAfterDelete", "bundled", "sameFile", "load"}),
}


_MODIFIERS = "public|private|protected|internal|static|final|synchronized|unsafe|extern|async|override|sealed|virtual|abstract|native|partial"
_RESULT_TYPE = r"[A-Za-z_][\w.]*(?:<[^()=;]*>)?(?:\[\])*\??"


def _loader_lookup_line_indices(lang: str, text: str) -> set[int]:
    """0-based line indices of the generated lookup function(s) (plus top-level imports) in a loader file."""
    names = LOADER_LOOKUP_FUNCTIONS.get(lang, frozenset())
    if not names:
        return set()
    lines = text.splitlines()
    if lang == "python":
        allowed: set[int] = set()
        try:
            tree = ast.parse(text)
            for node in ast.walk(tree):
                if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and node.name in names:
                    allowed.update(range(node.lineno - 1, node.end_lineno or node.lineno))
            return allowed
        except SyntaxError:
            in_py_fn = False
            base_indent = 0
            py_pat = re.compile(rf"^(\s*)(?:async\s+)?def\s+(?:{'|'.join(re.escape(n) for n in sorted(names))})\s*\(")
            for idx, line in enumerate(lines):
                if m := py_pat.match(line):
                    in_py_fn = True
                    base_indent = len(m.group(1))
                    allowed.add(idx)
                elif in_py_fn:
                    if not line.strip() or len(line) - len(line.lstrip()) > base_indent:
                        allowed.add(idx)
                    else:
                        in_py_fn = False
            return allowed
    allowed = set()
    in_go_import = False
    in_fn = False
    expr_body = False
    depth = 0
    alt = "|".join(re.escape(n) for n in sorted(names))
    decl_pat = {
        "typescript": re.compile(rf"\bfunction\s+(?:{alt})\s*\("),
        "go": re.compile(rf"\bfunc\s+(?:\([^)]*\)\s*)?(?:{alt})\s*\("),
        # a DECLARATION of one of the functions: its modifiers, its result type and its name. A call of one (`x = probe(..)`,
        # `return load(..)`) opens nothing.
        "csharp": re.compile(rf"^\s*(?:(?:{_MODIFIERS})\s+)+{_RESULT_TYPE}\s+(?:{alt})\s*\("),
        "java": re.compile(rf"^\s*(?:(?:{_MODIFIERS})\s+)+{_RESULT_TYPE}\s+(?:{alt})\s*\("),
    }.get(lang)
    for idx, line in enumerate(lines):
        stripped = line.strip()
        if not in_fn:
            if stripped.startswith("import "):
                allowed.add(idx)
                if lang == "go" and "(" in stripped and ")" not in stripped:
                    in_go_import = True
                continue
            if in_go_import:
                allowed.add(idx)
                if ")" in stripped:
                    in_go_import = False
                continue
            if decl_pat is not None and decl_pat.search(line):
                in_fn = True
                depth = line.count("{") - line.count("}")
                expr_body = depth == 0 and "=>" in line
                allowed.add(idx)
                if (not expr_body and depth <= 0 and "{" in line) or (expr_body and stripped.endswith(";")):
                    in_fn = False
                    expr_body = False
                    depth = 0
        else:
            allowed.add(idx)
            if expr_body:
                if stripped.endswith(";"):
                    in_fn = False
                    expr_body = False
            else:
                depth += line.count("{") - line.count("}")
                if depth <= 0:
                    in_fn = False
                    depth = 0
    return allowed


def _strip_loader_allowed(lang: str, text: str) -> str:
    allowed = _loader_lookup_line_indices(lang, text)
    if not allowed:
        return text
    lines = text.splitlines()
    patterns = [p for cap in LOADER_CAPABILITIES[lang] for p in LOADER_ALLOWED[lang].get(cap, [])]
    names = loader_environment(lang)
    constants = environment_constants(text)

    def documented_read(match: re.Match) -> str:
        argument = match.group(1).strip()
        literal = argument[1:-1] if len(argument) > 1 and argument[0] == argument[-1] and argument[0] in "\"'" else None
        return " " if argument in constants or literal in names else match.group(0)

    for idx in allowed:
        if 0 <= idx < len(lines):
            ln = lines[idx]
            for pattern in patterns:
                ln = re.sub(pattern, " ", ln)
            ln = re.sub(ENVIRONMENT_READ[lang], documented_read, ln)
            if "extract" in LOADER_CAPABILITIES[lang] and lang in ENVIRONMENT_HANDED:
                ln = re.sub(ENVIRONMENT_HANDED[lang], " ", ln)
            lines[idx] = ln
    return "\n".join(lines)


def filesystem_hits(lang: str, rel: str, text: str, already_stripped: bool = False) -> list[str]:
    """The file-system or environment primitives `text` (the code of file `rel`) uses that its file may not: all of them, except in the
    language's loader file, inside its generated lookup function(s), for the LOADER_ALLOWED primitives of its LOADER_CAPABILITIES."""
    undocumented = environment_literals(lang, text) if rel == LOADER_FILES.get(lang) else []
    if not already_stripped and rel == LOADER_FILES.get(lang):
        text = _strip_loader_allowed(lang, text)
    return [m.group(0) for pattern in FILESYSTEM[lang] if (m := re.search(pattern, text))] + undocumented


def filesystem_problems(lang: str, rel: str, text: str, already_stripped: bool = False) -> list[str]:
    return [f"{lang}: {rel} uses {hit!r}; only the generated native-library lookup ({LOADER_FILES.get(lang, 'none')}) may touch the file system "
            "or the environment, and only for the lookup's own capabilities (ISH_NATIVE_LIBRARY, bundled copy): "
            "the decision belongs in Rust or in targets/native_library.py, no glue.json entry allows it" for hit in filesystem_hits(lang, rel, text, already_stripped)]

# The one timer an SDK may use: waiting out the caller's own timeout. TypeScript has no blocking wait, so `Cancellation.wait(timeout)` is
# `setTimeout` for the delay Rust answered (`unionAnswer(.., "WaitTimeout", timeout).milliseconds`) or the caller's `timeout` (the other SDKs
# wait on their language's timeout primitive, which no rule names). Only the body of a method `wait(timeout...)` is read this way, and only
# a `setTimeout` whose delay is that answer or mentions `timeout`.
CALLER_WAIT = re.compile(r"\bwait\s*\(\s*timeout\b[^)]*\)[^{;]*\{")
CALLER_TIMER_DELAY = re.compile(r"^(?:[A-Za-z_]\w*\.milliseconds|timeout)$")


def drop_caller_timers(body: str) -> str:
    """The body without its `clearTimeout(..)` calls and without each `setTimeout(..)` call whose delay (the argument after the
    callback, with comments stripped) is the Rust-normalised milliseconds variable (or `timeout`); any literal delay or other
    `setTimeout` stays and is a finding."""
    body = re.sub(r"\bclearTimeout\(", "(", body)
    out, at = [], 0
    for match in re.finditer(r"\bsetTimeout\(", body):
        if match.start() < at:
            continue
        depth, end = 1, match.end()
        while end < len(body) and depth:
            depth += {"(": 1, ")": -1}.get(body[end], 0)
            end += 1
        call = body[match.end():end - 1]
        callback_end = call.find("),") + 2 if call.lstrip().startswith("(") else call.find(",") + 1
        delay = re.sub(r"/\*.*?\*/|//[^\n]*", "", call[callback_end:], flags=re.S).strip()
        out.append(body[at:match.start()])
        if CALLER_TIMER_DELAY.fullmatch(delay):
            out.append("(")
        else:
            out.append(body[match.start():end])
        at = end
    return "".join(out) + body[at:]


def without_caller_wait_timer(lang: str, text: str) -> str:
    """The text with the caller's own timeout timer inside `wait(timeout)` removed (TypeScript only)."""
    if lang != "typescript":
        return text
    out, at = [], 0
    for match in CALLER_WAIT.finditer(text):
        if match.start() < at:
            continue
        depth, end = 1, match.end()
        while end < len(text) and depth:
            depth += {"{": 1, "}": -1}.get(text[end], 0)
            end += 1
        out.append(text[at:match.end()])
        out.append(drop_caller_timers(text[match.end():end]))
        at = end
    return "".join(out) + text[at:]

# Banned everywhere, declared glue files included.
_RETRY = (r"\b(for|while)\b[^\n]*\b(retr(y|ies)|backoff|attempts?)\w*\b",
          r"\b(retr(y|ies)|backoff|attempts?)\w*\s*(\+\+|--|\+=|-=|\*=)", r"(\+\+|--)\s*(retr(y|ies)|backoff|attempts?)\w*\b")
# No SDK writes to the program's streams: a warning is Rust's to write, and a program cannot turn an SDK's own line off.
PRINTING = {
    "go": r'\bfmt\.Print\w*\(|\bos\.Std(err|out)\b|(?<![\w.])print(ln)?\(',
    "csharp": r'\bConsole\.(Error|Out|Write\w*)\b',
    "java": r'\bSystem\.(err|out)\b|\.printStackTrace\(',
    "typescript": r'\bconsole\.\w+\(|\bprocess\.std(err|out)\b',
    "rust": r'\b(e?print(ln)?|dbg)!',
    "go-c": r'\b(puts|fputs|printf|fprintf)\s*\(',
}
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
    + [("path traversal or normalisation", r'"\.\."|\bpath\.(normalize|resolve)\b')],
    "rust": [("retry/backoff loop", p) for p in _RETRY]
    + [("path traversal or normalisation", r'"\.\."|\bfs::canonicalize\b')],
    "go-c": [("retry/backoff loop", p) for p in _RETRY]
    + [("regular expression", r"\b(?:regcomp|regexec)\s*\("),
       ("path traversal or normalisation", r'"\.\."|\brealpath\s*\(')],
}
for _lang, _pattern in PRINTING.items():
    ALWAYS_BANNED[_lang].append(("print of its own", _pattern))
# Status-code decisions are the HTTP adapter's alone (it writes the status Rust chose); banned in every other file.
STATUS_DECISION = {
    "go": r"\bhttp\.Status[A-Z]\w+|\b[sS]tatus\w*\s*(==|!=|<=|>=|<|>)\s*[1-5]\d\d\b",
    "go-c": r"\b[sS]tatus\w*\s*(==|!=|<=|>=|<|>)\s*[1-5]\d\d\b",
    "csharp": r"\bHttpStatusCode\b|\bStatusCodes\.|\b[sS]tatus\w*\s*(==|!=|<=|>=|<|>)\s*[1-5]\d\d\b",
    "java": r"\bHttpURLConnection\.HTTP_|\bHttpStatus\b|\b[sS]tatus\w*\s*(\(\))?\s*(==|!=|<=|>=|<|>)\s*[1-5]\d\d\b",
    "typescript": r"\b[sS]tatus\w*\s*(===|!==|==|!=|<=|>=|<|>)\s*[1-5]\d\d\b",
    "rust": r"\bstatus\w*\s*(==|!=|<=|>=|<|>)\s*[1-5]\d\d\b",
}
# The one counting rule of every SDK gate (this file, check_generated.py's kernel cap and
# sdks/conformance/check_sdk_size_budget.py): a counted line is a non-blank line that is not a comment or documentation:
# line and block comment lines (doc comments included) and Python docstrings, which are Python's doc comments.
COMMENT = {"go": ("//", "/*", "*"), "go-c": ("//", "/*", "*"), "csharp": ("//", "/*", "*", "///"), "java": ("//", "/*", "*"),
           "python": ("#",), "typescript": ("//", "/*", "*"), "rust": ("//", "/*", "*", "//!", "///")}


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
KERNEL_FILES = {"java": set()}


def files(lang: str) -> list[Path]:
    base, patterns = SOURCES[lang]
    found = sorted({p for pattern in patterns for p in base.glob(pattern)})
    selected = [p for p in found if "kernel" not in p.relative_to(base).parts
                and p.relative_to(base).as_posix() not in KERNEL_FILES.get(lang, set())]
    if not selected:
        raise ValueError(f"{lang}: no SDK files match {patterns} under {base}")
    return selected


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
# The Python kernel modules (the runtime and the native loader, as in every other SDK where the loader is a kernel file) are
# plumbing, not schema-derived code: the file names come from the loader table of targets/native_library.py, not a second list.
PYTHON_HAND_WRITTEN = {"_kernel.py", Path(LOADER_FILES["python"]).name}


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
    _KERNEL_PLUMBING = {r"\b_?threading\.", r"\basyncio\.", r"\bctypes\b", r"\b_?inspect\."}
    for path in sorted((ROOT / PYTHON).rglob("*.py")):
        if "__pycache__" not in path.parts:  # every module, the hand-skipped kernel and operation table included
            rel = path.relative_to(ROOT).as_posix()
            raw = path.read_text(encoding="utf-8")
            stripped = _strip_loader_allowed("python", raw) if rel == LOADER_FILES.get("python") else raw
            code = "\n".join(line for _, line in counted(stripped, "python"))
            problems.extend(filesystem_problems("python", rel, code, already_stripped=True))
            if path.name in PYTHON_HAND_WRITTEN:
                for what, hit in python_rules.always_banned_hits(raw, False):
                    problems.append(f"python: {rel} contains a {what} ({hit!r}); this is portable behaviour: it belongs in Rust, "
                                    "not in host glue, and no glue.json entry can allow it")
                scanned = "\n".join(ln for ln in python_rules.code_lines(stripped) if not python_rules._IMPORT.match(ln))
                for p in python_rules.BANNED:
                    if p not in _KERNEL_PLUMBING and (m := re.search(p, scanned)):
                        problems.append(f"python: {rel} uses banned primitive {m.group(0)!r}; move behaviour into Rust")
    if not (ROOT / LOADER_FILES["python"]).exists():
        problems.append(f"python: the loader file {LOADER_FILES['python']} is missing")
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
    if lang not in SOURCES:  # TypeScript is fully generated: no declared glue
        return 0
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
            problems.extend(filesystem_problems(lang, rel, "\n".join(lines)))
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
            text = without_caller_wait_timer(lang, "\n".join(lines))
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
