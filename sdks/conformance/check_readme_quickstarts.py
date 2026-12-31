#!/usr/bin/env python3
"""Catch README drift against the SDKs: every code block of every published README is checked against the current
generated SDKs, and so is every SDK name the prose mentions.

Documents: the root README, ``sdks/README.md``, every ``sdks/*/README.md`` and ``crates/ish-harness/README.md``.

1. Symbol check (no toolchain needed; ``--symbols-only`` runs only this): every Go, C#, Java, Python and TypeScript code
   block may only name SDK symbols that exist in the API lock of its language (``sdks/generator/api/<lang>.txt``). A
   snippet that still uses a removed type, method, field, keyword argument or import fails. Names from the language's
   standard library are listed in ``STDLIB``; names the snippet declares itself are accepted. The same holds for the prose:
   a name in backticks that looks like an SDK name (``open_storage_connector``, ``HttpAgentAdapter``) must be a name some SDK
   lock, the C ABI, the error catalogue or the repository itself declares.
2. README quickstarts: the six root-README quickstarts keep the entry points the SDK sources declare.
3. Block check (every block of every document, in every language), strict:
     Python      pyright, then run against a scripted OpenAI-compatible endpoint (``OPENAI_BASE_URL``)
     TypeScript  ``tsc`` under the SDK's strict tsconfig
     Go          ``go build`` and ``go vet``
     C#          ``dotnet build -warnaserror``
     Java        ``javac -Xlint:all -Werror``
     Rust        ``cargo clippy -D warnings`` (each block is an example of the ``ish-harness`` crate)
     C           ``cc -Wall -Wextra -Werror``
   A block is a whole program or a fragment; a fragment defines the context it needs, except the names the checker
   supplies: Go ``agent`` (an ``ish.Agent``), C# ``agent`` (an ``Agent``) and ``request`` (an ``AgentRunRequest``).
   A shell block that runs SDK code (``python -c "..."``) is checked as a Python block.
   ``--blocks-only`` runs layer 3 alone, ``--lang python`` (or ts, go, csharp, java, rust, c) narrows it.
"""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import atexit
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts"))
import own_home  # noqa: E402

README = ROOT / "README.md"
DOC_ROOT = ROOT  # where the documents are read from (--docs-root reads another tree, to check an older revision of them)
API_LOCKS = ROOT / "sdks/generator/api"


def snippet_docs() -> tuple[str, ...]:
    """The published READMEs whose code is checked: the root, the SDK overview, every SDK directory's and the Rust crate's."""
    sdks = sorted(path.relative_to(ROOT).as_posix() for path in (ROOT / "sdks").glob("*/README.md"))
    return ("README.md", "sdks/README.md", *sdks, "crates/ish-harness/README.md")


SNIPPET_DOCS = snippet_docs()
FENCE_LANGUAGE = {
    "go": "go", "csharp": "csharp", "cs": "csharp", "c#": "csharp", "java": "java",
    "python": "python", "py": "python", "typescript": "typescript", "ts": "typescript",
    "rust": "rust", "rs": "rust", "c": "c",
}
# The languages whose blocks the toolchain-free symbol layer reads (Rust and C blocks are only compiled).
SYMBOL_LANGUAGES = ("go", "csharp", "java", "python", "typescript")
SHELL_FENCES = {"bash", "sh", "shell", "console", "zsh"}
# Standard-library and language names a snippet may use without an SDK declaration. Members reached through one of
# these (``fmt.Println``, ``Console.WriteLine``, ``asyncio.run``) are not checked.
STDLIB = {
    "go": {
        "context", "fmt", "log", "errors", "os", "json", "time", "strings", "http", "testing", "Background", "Println",
        "Printf", "Fatal", "As", "Is", "RawMessage", "Marshal", "Unmarshal", "Duration", "Second", "Millisecond",
        "Context", "Getenv", "Error", "String", "Itoa",
    },
    "csharp": {
        "System", "Console", "WriteLine", "Uri", "Task", "ValueTask", "CancellationToken", "JsonNode", "JsonElement",
        "JsonObject", "JsonArray", "JsonSerializer", "Parse", "GetRawText", "GetProperty", "GetString", "GetInt32",
        "GetBoolean", "TryGetProperty", "ToString", "TimeSpan", "FromSeconds", "Environment", "GetEnvironmentVariable",
        "List", "Dictionary", "IReadOnlyDictionary", "Text", "Json", "Nodes", "Threading", "Tasks", "Collections",
        "Generic", "Linq", "IO", "Exception", "NotSupportedException", "InvalidOperationException", "ArgumentException",
        "Message", "FromResult", "CompletedTask", "Delay", "Add", "Count", "Length", "Empty", "Value", "Key",
        "Serialize", "Deserialize", "WebApplication", "CreateBuilder", "Build", "Run", "MapGet", "MapPost",
        "CancellationTokenSource", "Token", "FromMinutes", "FromMilliseconds",
    },
    "java": {
        "System", "out", "err", "println", "printf", "String", "List", "Map", "Set", "Optional", "Exception",
        "RuntimeException", "IllegalArgumentException", "Integer", "Long", "Double", "Boolean", "Object", "JsonNode",
        "ObjectNode", "ArrayNode", "ObjectMapper", "path", "asText", "asInt", "asLong", "asBoolean", "get", "has",
        "size", "isEmpty", "of", "copyOf", "toString", "getMessage", "CompletableFuture", "CompletionStage",
        "completedFuture", "supplyAsync", "Duration", "ofSeconds", "ofMillis", "Thread", "java", "util", "io", "nio",
        "concurrent", "com", "fasterxml", "jackson", "databind", "node", "getenv", "Files", "Path", "Paths",
        "readString", "writeString", "join", "Override", "var", "close", "equals", "length", "readTree",
        "valueToTree", "writeValueAsString", "put", "add",
    },
    "python": {
        "asyncio", "json", "os", "sys", "pathlib", "Path", "typing", "Any", "Optional", "dataclasses", "time",
        "tempfile", "run", "print", "dumps", "loads", "environ", "getenv", "get", "items", "keys", "values", "append",
        "sleep", "gather", "create_task", "TemporaryDirectory", "mkdtemp", "exists", "read_text", "write_text",
        "self", "True", "False", "None", "Exception", "ValueError", "RuntimeError", "KeyError", "TypeError", "str",
        "int", "float", "bool", "dict", "list", "len", "range", "isinstance", "format", "join", "split", "strip",
        "lower", "upper", "startswith", "endswith", "replace", "update", "pop", "setdefault", "uuid", "uuid4", "hex",
        "datetime", "now", "contextlib", "suppress", "AsyncIterator", "Iterator", "Callable", "Awaitable", "end",
        "flush", "sep",
    },
    "typescript": {
        "console", "log", "error", "JSON", "stringify", "parse", "Promise", "resolve", "reject", "all", "Error",
        "String", "Number", "Boolean", "Object", "Array", "Record", "Map", "Set", "AbortController", "AbortSignal",
        "signal", "abort", "process", "env", "exit", "then", "catch", "finally", "length", "push", "map", "filter",
        "join", "keys", "values", "entries", "assign", "Date", "now", "toISOString", "setTimeout", "Uint8Array",
        "TextEncoder", "TextDecoder", "encode", "decode", "Buffer", "from", "toString", "unknown", "string", "number",
        "boolean", "void", "null", "undefined", "never", "any", "true", "false", "as", "const", "async", "await",
        "readonly", "type", "interface", "import", "export", "node", "fs", "path", "os", "url", "mkdtemp", "tmpdir",
        "rm", "readFile", "writeFile", "join", "message", "name", "code", "get", "set", "has", "includes",
        # JSON Schema keywords used in tool parameter literals.
        "properties", "required", "items", "description", "enum", "additionalProperties",
    },
}
# User-supplied names the READMEs use as placeholders for the reader's own model, tool or handler.
PLACEHOLDERS = {"my_model", "my_tool", "ReviewAsync"}
DECLARATION = {
    "go": r"(?:\bfunc\s+(?:\([^)]*\)\s*)?|\btype\s+|\bvar\s+|\bconst\s+)(\w+)|(\w+(?:\s*,\s*\w+)*)\s*:?=(?!=)",
    # a method or local function the snippet declares: a modifier, a return type, the name and `(` (`static Task<object> LookupPrice(`)
    "csharp": r"\b(?:static|public|private|internal|async)\s+(?:[\w.]+(?:<[^>]*>)?\??(?:\[\])?\s+)+(\w+)\s*\(|\b(?:class|record|struct|interface|enum|var|void|async\s+\w+)\s+(\w+)|\b\w+(?:<[^>]*>)?\??\s+(\w+)\s*(?:=|;|\))",
    "java": r"\b(?:class|record|interface|enum|var|void)\s+(\w+)|\b\w+(?:<[^>]*>)?\s+(\w+)\s*(?:=|;|\)|:)",
    "python": r"\bdef\s+(\w+)\s*\(([^)]*)\)|\b(?:def|class)\s+(\w+)|^\s*(\w+(?:\s*,\s*\w+)*)\s*=(?!=)|\bfor\s+(\w+)|\bas\s+(\w+)|\bimport\s+(\w+)",
    "typescript": r"\b(?:const|let|var|function|class|interface|type)\s+(\w+)|\b(\w+)\s*=>|\(\s*(\w+)\s*(?::|\))",
}


def run_tool(command: list[str], **kwargs) -> subprocess.CompletedProcess:
    """Run a build tool; Windows installs npm and mvn as .cmd files, found only by full path."""
    return subprocess.run([shutil.which(command[0]) or command[0], *command[1:]], **kwargs)


def strip_code(code: str, language: str) -> str:
    """Drop comments and string literal contents so only code identifiers remain."""
    if language == "python":
        code = re.sub(r'"""[\s\S]*?"""', '""', code)
        code = re.sub(r"\b[rRbBfFuU]{1,2}(?=[\"'])", "", code)
    code = re.sub(r'"(?:\\.|[^"\\\n])*"', '""', code)
    if language in ("python", "typescript"):
        code = re.sub(r"'(?:\\.|[^'\\\n])*'", "''", code)
    if language == "typescript":
        code = re.sub(r"`[^`]*`", "``", code)
    if language == "go":
        code = re.sub(r"`[^`]*`", "``", code)
    if language == "python":
        code = re.sub(r"#[^\n]*", "", code)
    else:
        code = re.sub(r"/\*[\s\S]*?\*/", "", code)
        code = re.sub(r"//[^\n]*", "", code)
    return code


def lock_vocabulary(language: str) -> set[str]:
    return set(re.findall(r"\w+", (API_LOCKS / f"{language}.txt").read_text(encoding="utf-8")))


def python_module_exports(lock: str) -> dict[str, set[str]]:
    exports: dict[str, set[str]] = {}
    for line in lock.splitlines():
        module, _, rest = line.partition(": ")
        match = re.match(r"(?:__all__|export|class|(?:async )?def|attribute|const)\s+(\w+)", rest)
        if match:
            exports.setdefault(module, set()).add(match.group(1))
    return exports


def snippet_symbols(code: str, language: str) -> tuple[set[str], set[str]]:
    """Return (names the snippet uses from the SDK or its language, names the snippet declares)."""
    clean = strip_code(code, language)
    declared: set[str] = set()
    for match in re.finditer(DECLARATION[language], clean, re.MULTILINE):
        for group in match.groups():
            if group:
                declared.update(re.split(r"[\s:=*]", name.strip())[0] for name in group.split(",") if name.strip())
    used: set[str] = set()
    # Skip import lines and members reached through a standard-library name.
    body = "\n".join(line for line in clean.splitlines()
                      if not re.match(r"\s*(?:import\b|from\s+\S+\s+import\b|using\s+[\w.]+\s*;|package\b)", line))
    if language == "go":
        body = re.sub(r"(?ms)^import\s*\(.*?^\)", "", body)
    stdlib = STDLIB[language]
    for match in re.finditer(r"(?<![\w.])([A-Za-z_]\w*)((?:\s*\.\s*[A-Za-z_]\w*)*)", body):
        head, chain = match.group(1), match.group(2)
        if head in stdlib and head not in declared:
            continue
        members = re.findall(r"[A-Za-z_]\w*", chain)
        if head[0].isupper() or (language in ("python", "typescript") and head not in declared):
            used.add(head)
        used.update(members)
    if language == "python":
        used.update(re.findall(r"[(,]\s*(\w+)=(?!=)", body))
    if language == "typescript":
        used.update(re.findall(r"(?:^|[{,])\s*(\w+)\??:(?!:)", body, re.MULTILINE))
    if language == "go":
        used.update(re.findall(r"(?:^|[{,])\s*([A-Z]\w*):", body, re.MULTILINE))
    return used, declared


KEYWORDS = {
    "go": {"func", "return", "if", "err", "nil", "defer", "range", "for", "var", "const", "type", "struct", "map",
           "string", "int", "int64", "bool", "any", "byte", "go", "chan", "select", "switch", "case", "default",
           "else", "break", "continue", "new", "make", "len", "append", "true", "false", "interface", "error"},
    "csharp": {"using", "var", "new", "await", "async", "return", "if", "else", "foreach", "in", "for", "null",
               "true", "false", "string", "int", "long", "bool", "object", "void", "static", "public", "private",
               "internal", "class", "record", "sealed", "readonly", "throw", "try", "catch", "finally", "is", "out",
               "ref", "params", "nameof", "typeof", "default", "this", "base", "init", "get", "set", "double",
               "dynamic", "when", "switch", "case", "break", "continue", "with", "and", "or", "not", "value"},
    "java": {"try", "catch", "finally", "new", "return", "if", "else", "for", "while", "null", "true", "false",
             "final", "static", "public", "private", "class", "void", "int", "long", "boolean", "double", "throws",
             "throw", "this", "super", "instanceof", "var", "default", "switch", "case", "break", "continue",
             "record", "interface", "extends", "implements"},
    "python": {"async", "await", "def", "class", "return", "if", "elif", "else", "for", "in", "while", "try",
               "except", "finally", "with", "as", "import", "from", "not", "and", "or", "is", "lambda", "yield",
               "pass", "raise", "break", "continue", "global", "nonlocal", "del", "assert"},
    "typescript": {"new", "return", "if", "else", "for", "of", "in", "while", "try", "catch", "finally", "throw",
                   "typeof", "instanceof", "this", "let", "var", "function", "class", "extends", "implements",
                   "satisfies", "keyof", "switch", "case", "break", "continue", "default", "yield", "delete"},
}


def check_snippet(code: str, language: str, vocabulary: set[str], python_exports: dict[str, set[str]] | None = None
                  ) -> list[str]:
    """Return the SDK names a snippet uses that the language's API lock does not declare."""
    used, declared = snippet_symbols(code, language)
    allowed = vocabulary | declared | STDLIB[language] | KEYWORDS[language] | PLACEHOLDERS
    missing = sorted(name for name in used if name not in allowed and not name.isdigit())
    problems = [f"unknown symbol `{name}`" for name in missing]
    if language == "python" and python_exports is not None:
        for module, names in re.findall(r"^\s*from\s+(ish(?:\.\w+)*)\s+import\s+(\([\w\s,]+\)|[\w ,]+)", code, re.MULTILINE):
            for name in (n.strip().split(" as ")[0] for n in names.strip("()").replace("\n", " ").split(",")):
                if name and name not in python_exports.get(module, set()):
                    problems.append(f"`from {module} import {name}`: not exported by {module}")
    if language == "typescript":
        for names, module in re.findall(r"import\s*(?:type\s*)?\{([^}]*)\}\s*from\s*\"([^\"]+)\"", code):
            if module != "ish-harness":
                continue
            for name in (n.strip().split(" as ")[0].removeprefix("type ").strip() for n in names.split(",")):
                if name and name not in vocabulary:
                    problems.append(f"`import {{ {name} }} from \"ish-harness\"`: not exported")
    if language == "go" and re.search(r'"github\.com/ish-harness/ish-harness/sdks/go"(?!/)', code):
        problems.append("imports the removed root package github.com/ish-harness/ish-harness/sdks/go (use .../sdks/go/ish)")
    return problems


def code_blocks(text: str) -> list[tuple[str, int, str]]:
    """Return (language, starting line, code) for every fenced block whose tag names a checked language."""
    blocks = []
    for match in re.finditer(r"^```([^\n`]*)\n([\s\S]*?)^```", text, re.MULTILINE):
        language = FENCE_LANGUAGE.get(match.group(1).strip().lower())
        if language:
            blocks.append((language, text.count("\n", 0, match.start()) + 1, match.group(2)))
    blocks += [("python", line, program) for line, program in shell_python_blocks(text)]
    return sorted(blocks, key=lambda block: block[1])


def shell_python_blocks(text: str) -> list[tuple[int, str]]:
    """(line, program) of every ``python -c "..."`` (also ``python3``, ``uv run python``) inside a shell block: SDK code that
    a README runs from the shell is checked like a Python block."""
    found = []
    for match in re.finditer(r"^```([^\n`]*)\n([\s\S]*?)^```", text, re.MULTILINE):
        if match.group(1).strip().lower() not in SHELL_FENCES:
            continue
        body_line = text.count("\n", 0, match.start(2)) + 1
        for command in re.finditer(r"\bpython3?\s+-c\s+(?:\"((?:\\.|[^\"\\])*)\"|'([^']*)')", match.group(2)):
            program = command.group(1) if command.group(1) is not None else command.group(2)
            program = re.sub(r'\\(["$`\\])', r"\1", program) if command.group(1) is not None else program
            line = body_line + match.group(2).count("\n", 0, command.start())
            found.append((line, program))
    return found


# ---------------------------------------------------------------------------------------------------------------
# Prose: the SDK names a README mentions in backticks, and every table that sets the SDKs side by side.
# ---------------------------------------------------------------------------------------------------------------

TABLE_LANGUAGES = {"python": "python", "typescript": "typescript", "go": "go", "c#": "csharp", "csharp": "csharp",
                   "java": "java", "rust": "rust"}

# Names a README may use that no SDK declares: another language's or the platform's own names, the spelling patterns
# the host-ergonomics table describes, and the placeholders of the documentation.
PROSE_ALLOWED = {
    # patterns and placeholders
    "snake_case", "camelCase", "PascalCase", "getX", "withX", "XRequest", "name_async", "NameAsync", "nameAsync",
    "AttachAsync", "CreateAsync", "x86_64", "ish_core", "libish_core", "try_from", "TryFrom",
    # standard-library and platform names of the SDK languages
    "Harness", "Some", "None", "Number", "Self", "Optional", "Cleaner", "Drop", "Promise", "Option", "Result", "Future",
    "CompletableFuture", "CompletionStage", "ValueTask", "BigInteger", "FinalizationRegistry", "AddCleanup",
    "UnicodeEncodeError", "InnerException", "getCause", "AutoCloseable", "IAsyncDisposable", "IDisposable",
    "AsyncDisposable", "ExecutionException", "ThreadPool", "JsonElement", "JsonNode", "RuntimeException",
    "StackOverflowError", "NativeLibrary", "OpenAI", "OpenAPI", "JSONRPC", "MacOS", "WebAssembly", "PyPI",
    "GitHub", "OpenTelemetry", "SQLite", "WebSocket", "TypeScript", "JavaScript", "PostgreSQL", "DataFrame",
    # the C ABI history lists operations and options that no longer exist, by design, and the table of the callback payloads
    # names JSON value kinds rather than members
    "blocking_call_in_async_context", "connector_query", "connector_scan", "normalized_arguments", "string_or_null",
}


def table_rows(text: str) -> list[tuple[int, int, list[str]]]:
    """(table, line, cells) of every row of every Markdown table outside code blocks, separator rows left out."""
    rows = []
    in_code = False
    table = 0
    for number, line in enumerate(text.splitlines(), 1):
        if line.startswith("```"):
            in_code = not in_code
        if in_code or not line.startswith("|"):
            table += 1
            continue
        cells = [cell.strip() for cell in line.strip().strip("|").split("|")]
        if all(re.fullmatch(r":?-{2,}:?", cell) for cell in cells):
            continue
        rows.append((table, number, cells))
    return rows


def named_languages(cell: str) -> set[str]:
    """The SDK languages a table cell names: "Python", "C# and Java", "Python, TypeScript, Go"."""
    words = re.split(r"\s*(?:,|\band\b|/)\s*", cell.strip().strip("`*").lower())
    found = {TABLE_LANGUAGES[word] for word in words if word in TABLE_LANGUAGES}
    return found if found and len(found) == len([word for word in words if word]) else set()


def name_tokens(span: str, single_words: bool = False) -> list[str]:
    """The identifiers of an inline code span that read as SDK names: snake_case, camelCase and PascalCase of two words or more."""
    found = []
    for token in re.findall(r"[A-Za-z_][A-Za-z0-9_]*", span):
        bare = token.strip("_")
        if len(bare) < 4 or re.fullmatch(r"[A-Z0-9_]+", token) or token in PROSE_ALLOWED:
            continue
        if ("_" in bare and re.search(r"[a-z]", bare)) or re.search(r"[a-z][A-Z]", bare) or re.fullmatch(r"(?:[A-Z][a-z0-9]+){2,}", bare):
            found.append(token)
        elif single_words and re.fullmatch(r"[A-Z][a-z]{3,}", token):
            found.append(token)
    return found


def words(text: str) -> set[str]:
    return set(re.findall(r"[A-Za-z_][A-Za-z0-9_]*", text))


def prose_vocabularies() -> tuple[dict[str, set[str]], set[str]]:
    """(the names of each SDK's API lock, the names any SDK, the C ABI, the error catalogue or the repository's tooling declares)."""
    per_language = {name: words((API_LOCKS / f"{name}.txt").read_text(encoding="utf-8"))
                    for name in ("python", "typescript", "go", "csharp", "java", "rust")}
    everything: set[str] = set().union(*per_language.values())
    everything |= words((ROOT / "sdks/c/abi/operations.json").read_text(encoding="utf-8"))
    everything |= words((ROOT / "sdks/c/include/ish.h").read_text(encoding="utf-8"))
    everything |= words((ROOT / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))
    tracked = subprocess.run(["git", "ls-files", "--cached", "--others", "--exclude-standard"], cwd=ROOT, text=True, capture_output=True).stdout.splitlines()
    for name in tracked:
        everything |= words(name.replace("-", "_"))
        if name.endswith(".toml"):
            everything |= words((ROOT / name).read_text(encoding="utf-8", errors="replace").replace("-", "_"))
        if name.endswith((".py", ".json", ".txt", ".toml", ".cs", ".rs", ".go", ".java", ".ts", ".h", ".c")) and not name.startswith(
                ("sdks/generator/api/", "sdks/generator/describe/", "sdks/conformance/tests/test_readme_quickstarts_gate.py",
                 "sdks/conformance/check_readme_quickstarts.py")) and (ROOT / name).stat().st_size < 4_000_000:
            everything |= words((ROOT / name).read_text(encoding="utf-8", errors="replace"))
    return per_language, everything


def declared(token: str, everything: set[str]) -> bool:
    """A name is declared when some source spells it; a name with a leading underscore is a suffix (`_with_tools`)."""
    if token in everything:
        return True
    return token.startswith("_") and any(word.endswith(token) for word in everything)


def check_prose(docs: tuple[str, ...] = SNIPPET_DOCS, doc_root: Path | None = None) -> list[str]:
    """Every SDK name in backticks must exist in some SDK, the ABI, the error catalogue or the repository's tooling; every name
    in a table row or column that belongs to one language must exist in that language's API lock."""
    per_language, everything = prose_vocabularies()
    errors = []
    for relative in docs:
        text = ((doc_root or DOC_ROOT) / relative).read_text(encoding="utf-8")
        prose = re.sub(r"^```[^\n]*\n[\s\S]*?^```", lambda m: "\n" * m.group(0).count("\n"), text, flags=re.MULTILINE)
        for number, line in enumerate(prose.splitlines(), 1):
            if line.startswith("|"):
                continue
            for span in re.findall(r"`([^`\n]+)`", line):
                for token in name_tokens(span):
                    if not declared(token, everything):
                        errors.append(f"{relative}:{number}: `{token}` is not declared by any SDK, the C ABI or the repository")
        rows = table_rows(prose)
        header_languages: dict[int, set[str]] = {}
        current = -1
        for table, number, cells in rows:
            if table != current:
                current = table
                header_languages = {index: named_languages(cell) for index, cell in enumerate(cells) if index and named_languages(cell)}
            row_languages = named_languages(cells[0]) if cells else set()
            for index, cell in enumerate(cells):
                languages = row_languages if (index and row_languages) else header_languages.get(index, set())
                for span in re.findall(r"`([^`\n]+)`", cell):
                    for token in name_tokens(span, single_words=bool(languages)):
                        if languages and not any(token in per_language[language] for language in languages):
                            errors.append(f"{relative}:{number}: `{token}` is not in the API lock of {', '.join(sorted(languages))}")
                        elif not languages and not declared(token, everything):
                            errors.append(f"{relative}:{number}: `{token}` is not declared by any SDK, the C ABI or the repository")
    return errors


def check_readme_symbols(docs: tuple[str, ...] = SNIPPET_DOCS) -> list[str]:
    vocabularies = {language: lock_vocabulary(language) for language in SYMBOL_LANGUAGES}
    python_exports = python_module_exports((API_LOCKS / "python.txt").read_text(encoding="utf-8"))
    errors = []
    for relative in docs:
        for language, line, code in code_blocks((DOC_ROOT / relative).read_text(encoding="utf-8")):
            if language not in vocabularies:
                continue
            for problem in check_snippet(code, language, vocabularies[language], python_exports):
                errors.append(f"{relative}:{line} ({language}): {problem}")
    return errors


def snippet_for(language: str) -> str:
    text = README.read_text()
    match = re.search(
        rf"^### {re.escape(language)}\s*$([\s\S]*?)(?=^### |^## |\Z)",
        text,
        re.MULTILINE,
    )
    if match is None:
        raise ValueError(f"README is missing the {language} quickstart section")
    code = re.search(r"```[^\n]*\n([\s\S]*?)\n```", match.group(1))
    if code is None:
        raise ValueError(f"README {language} section has no code sample")
    return code.group(1)


def require(snippet: str, values: tuple[str, ...], language: str) -> None:
    missing = [value for value in values if value not in snippet]
    if missing:
        raise ValueError(f"README {language} sample is missing API text: {missing}")


def compile_rust_quickstart(snippet: str) -> None:
    examples = ROOT / "crates/ish-harness/examples"
    examples.mkdir(exist_ok=True)
    source = examples / "readme_quickstart.rs"
    if source.exists():
        raise ValueError(f"refusing to overwrite existing Rust example: {source}")
    source.write_text(snippet + "\n")
    try:
        run_tool(
            ["cargo", "check", "-p", "ish-harness", "--example", "readme_quickstart"],
            cwd=ROOT,
            check=True,
        )
    finally:
        source.unlink(missing_ok=True)
        try:
            examples.rmdir()
        except OSError:
            pass


def compile_typescript_quickstart(snippet: str) -> None:
    source = ROOT / "sdks/typescript/src/__readme_quickstart.ts"
    if source.exists():
        raise ValueError(f"refusing to overwrite existing TypeScript sample: {source}")
    source.write_text(snippet + "\n")
    try:
        run_tool(
            ["npm", "exec", "tsc", "--", "--noEmit", "-p", "tsconfig.json"],
            cwd=ROOT / "sdks/typescript",
            check=True,
        )
    finally:
        source.unlink(missing_ok=True)


def go_is_program(snippet: str) -> bool:
    """A Go sample that is a whole program (its own `package main` and `func main`), not a body to wrap into a test."""
    return re.search(r"(?m)^package\s+main\s*$", snippet) is not None and re.search(r"(?m)^func\s+main\s*\(\s*\)", snippet) is not None


def go_test_source(snippet: str) -> str:
    """A Go sample that is a fragment (an import block, then statements) as the body of a test function."""
    match = re.search(r"(?ms)^import\s*\(.*?^\)", snippet)
    if match is None:
        raise ValueError("README Go sample must be a program (package main, func main) or use an import block")
    imports, body = match.group(0), snippet[match.end():].strip()
    return "package tests\n\n" + imports + '\nimport "testing"\n\n' + "func TestReadmeQuickstartCompile(t *testing.T) {\n" + body + "\n}\n"


def compile_go_quickstart(snippet: str) -> None:
    """A whole program is built as the program it is (its own `package main` directory inside the SDK module, so its import resolves
    to the generated SDK); a fragment is compiled as the body of a test."""
    if go_is_program(snippet):
        directory = ROOT / "sdks/go/tests/readme_quickstart_program"
        if directory.exists():
            raise ValueError(f"refusing to overwrite existing Go sample: {directory}")
        directory.mkdir()
        try:
            (directory / "main.go").write_text(snippet if snippet.endswith("\n") else snippet + "\n")
            run_tool(["go", "vet", "./tests/readme_quickstart_program/"], cwd=ROOT / "sdks/go", check=True)
            run_tool(["go", "build", "-o", os.devnull, "./tests/readme_quickstart_program/"], cwd=ROOT / "sdks/go", check=True)
        finally:
            shutil.rmtree(directory, ignore_errors=True)
        return
    source = ROOT / "sdks/go/tests/readme_quickstart_compile_test.go"
    if source.exists():
        raise ValueError(f"refusing to overwrite existing Go sample: {source}")
    source.write_text(go_test_source(snippet))
    try:
        run_tool(
            ["go", "test", "-run", "^$", "-count=1", "./tests/"],
            cwd=ROOT / "sdks/go",
            check=True,
        )
    finally:
        source.unlink(missing_ok=True)


def compile_csharp_quickstart(snippet: str) -> None:
    lines = snippet.splitlines()
    usings = []
    while lines and re.match(r"^using\s+[A-Za-z0-9_.]+\s*;\s*$", lines[0]):
        usings.append(lines.pop(0))
    body = "\n".join(lines).strip()
    source = ROOT / "sdks/csharp/tests/ReadmeQuickstartCompile.cs"
    if source.exists():
        raise ValueError(f"refusing to overwrite existing C# sample: {source}")
    source.write_text(
        "\n".join(usings) + "\n\ninternal static class ReadmeQuickstartCompile\n{\n"
        "    internal static void CompileOnly()\n    {\n"
        + "\n".join("        " + line for line in body.splitlines())
        + "\n    }\n}\n"
    )
    try:
        run_tool(
            ["dotnet", "build", "tests/Ish.Harness.Tests.csproj", "--nologo"],
            cwd=ROOT / "sdks/csharp",
            check=True,
        )
    finally:
        source.unlink(missing_ok=True)


def compile_java_quickstart(snippet: str) -> None:
    imports = "\n".join(line for line in snippet.splitlines() if line.startswith("import "))
    body = "\n".join(line for line in snippet.splitlines() if not line.startswith("import ")).strip()
    source = ROOT / "sdks/java/src/test/java/io/github/ishharness/ReadmeQuickstartCompileTest.java"
    if source.exists():
        raise ValueError(f"refusing to overwrite existing Java sample: {source}")
    source.parent.mkdir(parents=True, exist_ok=True)
    source.write_text(
        "package io.github.ishharness;\n\n" + imports + "\n\n"
        + "final class ReadmeQuickstartCompileTest {\n  void compileOnly() throws Exception {\n"
        + "\n".join("    " + line for line in body.splitlines())
        + "\n  }\n}\n"
    )
    try:
        # -U retries artifacts a cached failed download marked missing.
        run_tool(["mvn", "-q", "-U", "test-compile"], cwd=ROOT / "sdks/java", check=True)
    finally:
        source.unlink(missing_ok=True)
        try:
            source.parent.rmdir()
        except OSError:
            pass


# ---------------------------------------------------------------------------------------------------------------
# Layer 3: every block of every document, compiled (TypeScript, Go, C#, Java) or run offline (Python).
# ---------------------------------------------------------------------------------------------------------------

BLOCK_LANGUAGES = ("python", "typescript", "go", "csharp", "java", "rust", "c")
BLOCK_LANGUAGE_ALIASES = {"ts": "typescript", "cs": "csharp", "rs": "rust"}
BLOCK_TIMEOUT_SECONDS = 90


def all_blocks(language: str) -> list[tuple[str, int, str]]:
    """(document, starting line, code) of every block of `language` in the checked documents."""
    return [(relative, line, code) for relative in SNIPPET_DOCS
            for block_language, line, code in code_blocks((DOC_ROOT / relative).read_text(encoding="utf-8"))
            if block_language == language]


def _dummy_arguments(schema: dict) -> dict:
    values = {"string": "x", "integer": 1, "number": 1.0, "boolean": True, "array": [], "object": {}}
    properties = schema.get("properties", {})
    return {name: values.get(properties.get(name, {}).get("type"), "x") for name in schema.get("required", [])}


class ScriptedModel(BaseHTTPRequestHandler):
    """An OpenAI-compatible chat endpoint with a fixed script: the first model call of a run that offers tools calls the
    first tool with placeholder arguments; the next answers "ok". Answers streaming requests as server-sent events."""

    def log_message(self, *_args) -> None:
        pass

    def do_POST(self) -> None:  # noqa: N802
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))) or b"{}")
        if not self.path.rstrip("/").endswith("/chat/completions"):
            self.send_error(404, f"the scripted model serves chat completions only, not {self.path}")
            return
        tools = body.get("tools") or []
        called = any(message.get("role") == "tool" for message in body.get("messages", []))
        call = None
        if tools and not called:
            function = tools[0]["function"]
            call = {"id": "call_1", "type": "function", "function": {
                "name": function["name"], "arguments": json.dumps(_dummy_arguments(function.get("parameters", {})))}}
        usage = {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
        if body.get("stream"):
            delta = {"tool_calls": [{"index": 0, **call}]} if call else {"content": "ok"}
            events = [{"choices": [{"index": 0, "delta": delta}]},
                      {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls" if call else "stop"}], "usage": usage}]
            payload = "".join(f"data: {json.dumps(event)}\n\n" for event in events) + "data: [DONE]\n\n"
            content_type = "text/event-stream"
        else:
            message = {"role": "assistant", "content": None if call else "ok", **({"tool_calls": [call]} if call else {})}
            payload = json.dumps({"choices": [{"index": 0, "message": message,
                                                "finish_reason": "tool_calls" if call else "stop"}], "usage": usage})
            content_type = "application/json"
        data = payload.encode()
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def scripted_model_server() -> tuple[ThreadingHTTPServer, str]:
    server = ThreadingHTTPServer(("127.0.0.1", 0), ScriptedModel)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, f"http://127.0.0.1:{server.server_address[1]}/v1"


def native_library() -> Path:
    """The Rust core library the Python SDK loads: ISH_NATIVE_LIBRARY, else the newest local cargo build."""
    configured = os.environ.get("ISH_NATIVE_LIBRARY", "").strip()
    if configured:
        return Path(configured)
    names = ("libish_core.so", "libish_core.dylib", "ish_core.dll")
    found = [path for profile in ("release", "debug") for name in names
             if (path := ROOT / "target" / profile / name).is_file()]
    if not found:
        raise ValueError("no Rust core library: run `cargo build -p ish-core` or set ISH_NATIVE_LIBRARY")
    return max(found, key=lambda path: path.stat().st_mtime)


PYTHON_DRIVER = """\
import asyncio, sys
_sleep = asyncio.sleep
async def sleep(delay, *args, **kwargs):  # a documented "serve until stopped" wait does not hold the check up
    return await _sleep(0 if delay >= 60 else delay, *args, **kwargs)
asyncio.sleep = sleep
exec(compile(open(sys.argv[1], encoding="utf-8").read(), sys.argv[1], "exec"), {"__name__": "__main__"})
"""


PYRIGHT_VERSION = "1.1.414"


def pyright_command() -> list[str]:
    """A pyright to type-check the Python blocks with: the one on the path or importable, else one installed into a
    throwaway virtual environment (the CI job that runs this check has Python, Node and network)."""
    if shutil.which("pyright"):
        return ["pyright"]
    probe = subprocess.run([sys.executable, "-m", "pyright", "--version"], capture_output=True, text=True)
    if probe.returncode == 0:
        return [sys.executable, "-m", "pyright"]
    environment = Path(tempfile.mkdtemp(prefix="ish-readme-pyright-"))
    atexit.register(shutil.rmtree, environment, ignore_errors=True)
    subprocess.run([sys.executable, "-m", "venv", str(environment)], check=True, capture_output=True)
    binary = environment / ("Scripts" if os.name == "nt" else "bin")
    subprocess.run([str(binary / "python"), "-m", "pip", "install", "--quiet", f"pyright=={PYRIGHT_VERSION}"],
                   check=True, capture_output=True)
    return [str(binary / "python"), "-m", "pyright"]


def pyright_blocks(blocks: list[tuple[str, int, str]]) -> list[str]:
    """Type-check every Python block as a consumer of the SDK would (the SDK ships ``py.typed``)."""
    if not blocks:
        return []
    errors = []
    with tempfile.TemporaryDirectory() as scratch:
        directory = Path(scratch)
        names = {}
        for index, (relative, line, code) in enumerate(blocks):
            (directory / f"block{index}.py").write_text(code, encoding="utf-8")
            names[f"block{index}.py"] = f"{relative}:{line}"
        (directory / "pyrightconfig.json").write_text(json.dumps({
            "include": ["."], "extraPaths": [str(ROOT / "sdks/python/src")], "typeCheckingMode": "standard",
            "reportMissingModuleSource": False, "pythonVersion": "3.11",
            "reportUnusedCallResult": False, "reportUnusedVariable": False, "reportUnusedImport": False,
        }), encoding="utf-8")
        done = subprocess.run([*pyright_command(), "--outputjson"], cwd=directory, text=True, capture_output=True)
        try:
            report = json.loads(done.stdout)
        except json.JSONDecodeError:
            return [f"pyright did not run: {(done.stdout + done.stderr)[-600:]}"]
        for diagnostic in report.get("generalDiagnostics", []):
            if diagnostic.get("severity") != "error":
                continue
            where = names.get(Path(diagnostic["file"]).name, diagnostic["file"])
            row = diagnostic["range"]["start"]["line"]
            errors.append(f"{where} (python, pyright, block line {row + 1}): {diagnostic['message'].splitlines()[0]}")
    return errors


def run_python_blocks(blocks: list[tuple[str, int, str]]) -> list[str]:
    errors = pyright_blocks(blocks)
    return errors + run_python_programs(blocks)


def run_python_programs(blocks: list[tuple[str, int, str]]) -> list[str]:
    server, base_url = scripted_model_server()
    library = native_library()
    errors = []
    try:
        with tempfile.TemporaryDirectory() as scratch:
            driver = Path(scratch) / "driver.py"
            driver.write_text(PYTHON_DRIVER, encoding="utf-8")
            for index, (relative, line, code) in enumerate(blocks):
                directory = Path(scratch) / f"block{index}"
                directory.mkdir()
                source = directory / "block.py"
                source.write_text(code, encoding="utf-8")
                env = {**os.environ, "ISH_NATIVE_LIBRARY": str(library), "OPENAI_BASE_URL": base_url,
                       "OPENAI_API_KEY": "readme-check", "PYTHONPATH": str(ROOT / "sdks/python/src"), **own_home.variables(directory / "home")}
                try:
                    done = subprocess.run([sys.executable, str(driver), str(source)], cwd=directory, env=env,
                                          text=True, capture_output=True, timeout=BLOCK_TIMEOUT_SECONDS)
                except subprocess.TimeoutExpired:
                    errors.append(f"{relative}:{line} (python): did not finish in {BLOCK_TIMEOUT_SECONDS}s")
                    continue
                if done.returncode != 0:
                    detail = "\n    ".join(done.stderr.strip().splitlines()[-4:])
                    errors.append(f"{relative}:{line} (python): {detail}")
    finally:
        server.shutdown()
    return errors


def _fail(errors: list[str], language: str) -> None:
    if errors:
        raise ValueError(f"README {language} blocks do not run or compile against the current SDK:\n  "
                         + "\n  ".join(errors))


def compile_typescript_blocks(blocks: list[tuple[str, int, str]]) -> None:
    written = []
    try:
        for index, (_relative, _line, code) in enumerate(blocks):
            source = ROOT / f"sdks/typescript/src/__readme_block_{index}.ts"
            source.write_text(code + "\n", encoding="utf-8")
            written.append(source)
        done = run_tool(["npm", "exec", "tsc", "--", "--noEmit", "-p", "tsconfig.json"],
                        cwd=ROOT / "sdks/typescript", text=True, capture_output=True)
    finally:
        for source in written:
            source.unlink(missing_ok=True)
    if done.returncode != 0:
        where = {f"__readme_block_{index}.ts": f"{relative}:{line}" for index, (relative, line, _) in enumerate(blocks)}
        report = re.sub(r"src/(__readme_block_\d+\.ts)", lambda m: where[m.group(1)], done.stdout + done.stderr)
        _fail([report.strip()], "typescript")


GO_IMPORTS = {"context": "context", "errors": "errors", "fmt": "fmt", "log": "log", "os": "os", "time": "time",
              "strings": "strings", "json": "encoding/json"}
GO_SDK = "github.com/ish-harness/ish-harness/sdks/go/ish"


def go_source(code: str) -> tuple[str, str]:
    """(package name, source) of a Go block: a program as it is, a fragment wrapped in a package."""
    if re.search(r"^package\s+main\b", code, re.MULTILINE):
        return "main", code
    group = re.search(r"(?ms)^import\s*\(.*?^\)", code)
    body = code[:group.start()] + code[group.end():] if group else code
    if group:
        imports = group.group(0)
    else:
        names = [path for name, path in GO_IMPORTS.items() if re.search(rf"\b{name}\.", body)]
        names += [GO_SDK] if re.search(r"\bish\.", body) else []
        imports = "import (\n" + "".join(f'\t"{name}"\n' for name in names) + ")" if names else ""
    body = body.strip()
    if not re.match(r"(func|type|var|const)\b", body):
        params = "agent ish.Agent" if re.search(r"\bagent\b", body) and not re.search(r"\bagent\s*(?:,\s*\w+\s*)?:?=", body) else ""
        body = f"func readmeFragment({params}) {{\n{body}\n}}"
    return "readme", f"package readme\n\n{imports}\n\n{body}\n"


def compile_go_blocks(blocks: list[tuple[str, int, str]]) -> None:
    root = ROOT / "sdks/go/tests/readme_blocks"
    if root.exists():
        raise ValueError(f"refusing to overwrite existing Go samples: {root}")
    errors = []
    try:
        for index, (relative, line, code) in enumerate(blocks):
            directory = root / f"block{index}"
            directory.mkdir(parents=True)
            _package, source = go_source(code)
            (directory / "block.go").write_text(source, encoding="utf-8")
            done = run_tool(["go", "build", "-o", os.devnull, f"./tests/readme_blocks/block{index}"],
                            cwd=ROOT / "sdks/go", text=True, capture_output=True)
            if done.returncode == 0:
                done = run_tool(["go", "vet", f"./tests/readme_blocks/block{index}"],
                                cwd=ROOT / "sdks/go", text=True, capture_output=True)
            if done.returncode != 0:
                errors.append(f"{relative}:{line} (go): " + "\n    ".join((done.stdout + done.stderr).strip().splitlines()[:6]))
    finally:
        shutil.rmtree(root, ignore_errors=True)
    _fail(errors, "go")


def csharp_source(index: int, code: str) -> str:
    lines = code.strip().splitlines()
    usings = []
    while lines and re.match(r"^using\s+[A-Za-z0-9_.]+\s*;\s*$", lines[0]):
        usings.append(lines.pop(0))
    body = "\n".join(lines)
    context = ""
    if re.search(r"\bagent\b", body) and not re.search(r"\b(?:var|Agent)\s+agent\b", body):
        context += "        var agent = new Agent { Model = \"openai:gpt-4o\" };\n"
    if re.search(r"\brequest\b", body) and not re.search(r"\b(?:var|AgentRunRequest)\s+request\b", body):
        context += "        var request = new AgentRunRequest { UserPrompt = \"go\" };\n"
    header = ["using System;", "using System.Threading;", "using System.Threading.Tasks;", "using Ish.Harness;"]
    header += [use for use in usings if use not in header]
    # A fragment is wrapped in a method, which makes a few warnings that the fragment's reader never sees: an unused
    # local (CS0219, CS0168), a method without `await` (CS1998) and an unused local function (CS8321). Every other warning is
    # an error of the block.
    return ("#pragma warning disable CS0219, CS0168, CS1998, CS8321\n" + "\n".join(header)
            + f"\n\ninternal static class ReadmeBlock{index}\n{{\n    internal static async Task CompileOnly()\n    {{\n"
            + context + "\n".join("        " + line for line in body.splitlines()) + "\n    }\n}\n")


def compile_csharp_blocks(blocks: list[tuple[str, int, str]]) -> None:
    written = []
    try:
        for index, (_relative, _line, code) in enumerate(blocks):
            source = ROOT / f"sdks/csharp/tests/ReadmeBlock{index}.cs"
            source.write_text(csharp_source(index, code), encoding="utf-8")
            written.append(source)
        done = run_tool(["dotnet", "build", "tests/Ish.Harness.Tests.csproj", "--nologo", "-v", "q", "-warnaserror"],
                        cwd=ROOT / "sdks/csharp", text=True, capture_output=True)
    finally:
        for source in written:
            source.unlink(missing_ok=True)
    if done.returncode != 0:
        where = {f"ReadmeBlock{index}.cs": f"{relative}:{line}" for index, (relative, line, _) in enumerate(blocks)}
        errors = sorted({re.sub(r"^.*?(ReadmeBlock\d+\.cs)\((\d+),\d+\)", lambda m: where[m.group(1)] + f" (generated line {m.group(2)})", row)
                         for row in done.stdout.splitlines() if "error" in row and "ReadmeBlock" in row})
        _fail([re.sub(r"\s*\[/.*$", "", error) for error in errors] or [done.stdout[-2000:]], "csharp")


def java_source(index: int, code: str) -> str:
    imports = [line for line in code.splitlines() if line.startswith("import ")]
    body = "\n".join(line for line in code.splitlines() if not line.startswith("import ")).strip()
    if re.match(r"(?:public\s+)?(?:final\s+)?(?:class|record|interface)\b", body):
        raise ValueError("a Java README block is a fragment of statements, not a type declaration")
    wildcard = ["import io.github.ishharness.*;", "import java.util.*;"]
    return ("package io.github.ishharness;\n\n" + "\n".join(dict.fromkeys(imports + wildcard))
            + f"\n\nfinal class ReadmeBlock{index} {{\n  void compileOnly() throws Exception {{\n"
            + "\n".join("    " + line for line in body.splitlines()) + "\n  }\n}\n")


def compile_java_blocks(blocks: list[tuple[str, int, str]]) -> None:
    """Build the SDK with Maven, then compile every block with ``javac -Xlint:all -Werror`` against its classes."""
    java = ROOT / "sdks/java"
    done = run_tool(["mvn", "-q", "-U", "compile"], cwd=java, text=True, capture_output=True)
    if done.returncode != 0:
        _fail([(done.stdout + done.stderr)[-2000:]], "java")
    classpath_file = Path(tempfile.mkdtemp(prefix="ish-readme-java-")) / "classpath.txt"
    atexit.register(shutil.rmtree, classpath_file.parent, ignore_errors=True)
    done = run_tool(["mvn", "-q", "org.apache.maven.plugins:maven-dependency-plugin:3.7.0:build-classpath", f"-Dmdep.outputFile={classpath_file}"],
                    cwd=java, text=True, capture_output=True)
    if done.returncode != 0:
        _fail([(done.stdout + done.stderr)[-2000:]], "java")
    classpath = os.pathsep.join([str(java / "target/classes"), classpath_file.read_text(encoding="utf-8").strip()])
    sources = classpath_file.parent / "src"
    sources.mkdir()
    files = []
    for index, (_relative, _line, code) in enumerate(blocks):
        source = sources / f"ReadmeBlock{index}.java"
        source.write_text(java_source(index, code), encoding="utf-8")
        files.append(str(source))
    errors = []
    if files:
        done = run_tool(["javac", "-Xlint:all", "-Werror", "-proc:none", "-cp", classpath, "-d", str(classpath_file.parent / "out"), *files],
                        text=True, capture_output=True)
        if done.returncode != 0:
            where = {f"ReadmeBlock{index}.java": f"{relative}:{line}" for index, (relative, line, _) in enumerate(blocks)}
            errors = sorted({re.sub(r".*?(ReadmeBlock\d+\.java):(\d+):", lambda m: where[m.group(1)] + f" (generated line {m.group(2)}):", row)
                             for row in done.stderr.splitlines() if re.search(r"ReadmeBlock\d+\.java:\d+: (error|warning)", row)})
            errors = errors or [done.stderr[-2000:]]
    _fail(errors, "java")


RUST_CRATE = "crates/ish-harness"


def rust_source(code: str) -> str:
    """A Rust block is a program (it has ``fn main``) or a fragment of statements, which runs in a ``main`` of its own."""
    if re.search(r"\bfn\s+main\s*\(", code):
        return code
    return ("#![allow(unused_variables)]\nuse ish_harness::*;\n\nfn main() -> Result<(), Box<dyn std::error::Error>> {\n"
            + "\n".join("    " + line for line in code.splitlines()) + "\n    Ok(())\n}\n")


def compile_rust_blocks(blocks: list[tuple[str, int, str]]) -> None:
    """Every block is an example of the ``ish-harness`` crate, built by clippy with warnings denied."""
    if not blocks:
        return
    examples = ROOT / RUST_CRATE / "examples"
    created = not examples.exists()
    examples.mkdir(exist_ok=True)
    written = []
    try:
        for index, (_relative, _line, code) in enumerate(blocks):
            source = examples / f"__readme_block_{index}.rs"
            if source.exists():
                raise ValueError(f"refusing to overwrite existing Rust example: {source}")
            source.write_text(rust_source(code), encoding="utf-8")
            written.append(source)
        done = run_tool(["cargo", "clippy", "-p", "ish-harness", "--examples", "--locked", "--message-format", "short",
                         "--", "-D", "warnings"], cwd=ROOT, text=True, capture_output=True)
    finally:
        for source in written:
            source.unlink(missing_ok=True)
        if created:
            try:
                examples.rmdir()
            except OSError:
                pass
    if done.returncode != 0:
        where = {f"__readme_block_{index}.rs": f"{relative}:{line}" for index, (relative, line, _) in enumerate(blocks)}
        rows = [re.sub(r"^.*?(__readme_block_\d+\.rs):(\d+):\d+:", lambda m: where[m.group(1)] + f" (generated line {m.group(2)}):", row)
                for row in done.stderr.splitlines() if "__readme_block_" in row]
        _fail(sorted(set(rows)) or [done.stderr[-2000:]], "rust")


def c_source(code: str) -> str:
    if re.search(r"\bint\s+main\s*\(", code):
        return code
    return ('#include "ish.h"\n#include <stdio.h>\n\nint main(void) {\n' + "\n".join("    " + line for line in code.splitlines())
            + "\n    return 0;\n}\n")


def compile_c_blocks(blocks: list[tuple[str, int, str]]) -> None:
    """Every C block compiles against ``sdks/c/include/ish.h`` with ``-Wall -Wextra -Werror``."""
    errors = []
    with tempfile.TemporaryDirectory() as scratch:
        for index, (relative, line, code) in enumerate(blocks):
            source = Path(scratch) / f"block{index}.c"
            source.write_text(c_source(code), encoding="utf-8")
            done = run_tool(["cc", "-std=c11", "-Wall", "-Wextra", "-Werror", "-fsyntax-only", "-I", str(ROOT / "sdks/c/include"), str(source)],
                            text=True, capture_output=True)
            if done.returncode != 0:
                errors.append(f"{relative}:{line} (c): " + "\n    ".join(done.stderr.strip().splitlines()[:6]))
    _fail(errors, "c")


BLOCK_CHECKS = {
    "python": run_python_blocks,
    "typescript": compile_typescript_blocks,
    "go": compile_go_blocks,
    "csharp": compile_csharp_blocks,
    "java": compile_java_blocks,
    "rust": compile_rust_blocks,
    "c": compile_c_blocks,
}


def check_blocks(languages: tuple[str, ...]) -> None:
    for language in languages:
        blocks = all_blocks(language)
        result = BLOCK_CHECKS[language](blocks)
        if language == "python":
            _fail(result, "python")
        print(f"PASS: {len(blocks)} README {language} blocks "
              + ("run against a scripted model" if language == "python" else "compile against the current SDK"))


def main(argv: list[str] | None = None) -> int:
    argv = sys.argv[1:] if argv is None else argv
    global DOC_ROOT
    if "--docs-root" in argv:
        DOC_ROOT = Path(argv[argv.index("--docs-root") + 1]).resolve()
    symbol_errors = check_readme_symbols()
    if symbol_errors:
        raise ValueError("README snippets use symbols absent from the API locks (sdks/generator/api/*.txt):\n  "
                         + "\n  ".join(symbol_errors))
    print(f"PASS: README code blocks use only symbols in the API locks ({len(SNIPPET_DOCS)} documents)")
    prose_errors = check_prose()
    if prose_errors:
        raise ValueError("README prose names things no SDK declares:\n  " + "\n  ".join(prose_errors))
    print(f"PASS: every SDK name in the README prose, and every name in a per-language table cell, is declared ({len(SNIPPET_DOCS)} documents)")
    if "--symbols-only" in argv:
        return 0
    languages = BLOCK_LANGUAGES
    if "--lang" in argv:
        wanted = argv[argv.index("--lang") + 1]
        languages = (BLOCK_LANGUAGE_ALIASES.get(wanted, wanted),)
        if languages[0] not in BLOCK_LANGUAGES:
            raise ValueError(f"--lang takes one of {BLOCK_LANGUAGES}")
    if "--blocks-only" in argv:
        check_blocks(languages)
        return 0
    snippets = {name: snippet_for(name) for name in
                ("Rust", "Python", "TypeScript", "Go", "C#", "Java")}
    # 0.2.0 has no client: the quickstart builds an `Agent` from its members and runs it (design: simple-agent-api.md). Each SDK's
    # quickstart keeps its own spelling of exactly that: the import, the construction with the same model string, and `run`.
    require(snippets["Rust"], ("use ish_harness::Agent;", "Agent::new()", '.model("openai:gpt-4o")', ".run("), "Rust")
    require(snippets["Python"], ("from ish import Agent", "Agent(", 'model="openai:gpt-4o"', ".run("), "Python")
    require(snippets["TypeScript"], ('import { Agent } from "ish-harness"', "new Agent(", 'model: "openai:gpt-4o"', ".run("), "TypeScript")
    require(snippets["Go"], ("ish.Agent{", 'Model: "openai:gpt-4o"', ".Run("), "Go")
    require(snippets["C#"], ("new Agent", 'Model = "openai:gpt-4o"', ".Run("), "C#")
    require(snippets["Java"], ("new Agent()", '.withModel("openai:gpt-4o")', ".run("), "Java")
    for language, text in snippets.items():
        if re.search(r"\bIshClient\b|\bClientOptions\b|\bAgentHandlers\b", text):
            raise ValueError(f"README {language} quickstart names the removed client or handler table")
    compile_rust_quickstart(snippets["Rust"])
    compile(snippets["Python"], "README Python quickstart", "exec")
    compile_typescript_quickstart(snippets["TypeScript"])
    compile_go_quickstart(snippets["Go"])
    compile_csharp_quickstart(snippets["C#"])
    compile_java_quickstart(snippets["Java"])

    source_expectations = {
        "crates/ish-harness/src/agent.rs": ("pub struct Agent", "pub fn run(&self, prompt: impl Into<String>)", "pub fn stream(&self, prompt: impl Into<String>)"),
        "sdks/csharp/ish/Agent.g.cs": ("public sealed class Agent", "public AgentRunResponse Run(string prompt", "RunAsync(string prompt", "public AgentStream Stream(string prompt"),
        "sdks/java/src/main/java/io/github/ishharness/Agent.java": ("public final class Agent", "public AgentRunResponse run(String prompt)", "runAsync(String prompt)", "public AgentStream stream(String prompt)"),
        "sdks/go/ish/agent.go": ("type Agent struct", "func (a Agent) Run(prompt string)", "func (a Agent) RunAsync(prompt string)", "func (a Agent) Stream(prompt string)"),
        "sdks/typescript/src/classes.ts": ("export class Agent", "run(prompt: string", "async runAsync(prompt: string", "stream(prompt: string"),
        "sdks/python/src/ish/values.py": ("class Agent:", "def run(self, prompt: str", "async def run_async(self, prompt: str", "def stream(self, prompt: str"),
    }
    for relative, symbols in source_expectations.items():
        source = (ROOT / relative).read_text()
        for symbol in symbols:
            if symbol not in source:
                raise ValueError(f"README quickstart API is absent from {relative}: {symbol}")
    check_blocks(languages)
    print("PASS: all six README quickstarts match current SDK entry points")
    print("go, csharp and java: quickstarts compile against the generated SDKs (sdks/go/ish, sdks/csharp/ish, "
          "sdks/java); the entry points are generated, see sdks/generator/check_generated.py")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, ValueError) as error:
        print(f"FAIL: {error}", file=sys.stderr)
        raise SystemExit(1)
