#!/usr/bin/env python3
"""Catch README quickstart drift against the published SDK entry points.

Two layers:

1. Symbol check (no toolchain needed; ``--symbols-only`` runs only this): every Go, C#, Java, Python and TypeScript
   code block in the root README, ``sdks/README.md`` and the per-SDK READMEs may only name SDK symbols that exist in
   the API lock of its language (``sdks/generator/api/<lang>.txt``). A snippet that still uses a removed type, method,
   field, keyword argument or import fails. Names from the language's standard library are listed in ``STDLIB``;
   names the snippet declares itself are accepted.
2. Compile check: the six root-README quickstarts are compiled against the current SDKs.
3. Block check (every block of every document above, in every language): a TypeScript, Go, C# and Java block is
   compiled against the current SDK, so a wrong constructor form or keyword argument fails; a Python block is run
   against a scripted OpenAI-compatible endpoint (``OPENAI_BASE_URL``), so it constructs and runs offline. A block is a
   whole program or a fragment; a fragment defines the context it needs, except the names the checker supplies: Go
   ``client`` (an ``ish.IshClient``), C# ``ish`` (a ``IshClient``) and ``request`` (an ``AgentRunRequest``).
   ``--blocks-only`` runs layer 3 alone, ``--lang python`` (or ts, go, csharp, java) narrows it.
"""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading

ROOT = Path(__file__).resolve().parents[2]
README = ROOT / "README.md"
API_LOCKS = ROOT / "sdks/generator/api"
SNIPPET_DOCS = (
    "README.md",
    "sdks/README.md",
    "sdks/go/README.md",
    "sdks/csharp/README.md",
    "sdks/java/README.md",
    "sdks/python/README.md",
    "sdks/typescript/README.md",
)
FENCE_LANGUAGE = {
    "go": "go", "csharp": "csharp", "cs": "csharp", "c#": "csharp", "java": "java",
    "python": "python", "py": "python", "typescript": "typescript", "ts": "typescript",
}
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
    "csharp": r"\b(?:class|record|struct|interface|enum|var|void|async\s+\w+)\s+(\w+)|\b\w+(?:<[^>]*>)?\??\s+(\w+)\s*(?:=|;|\))",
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
    return blocks


def check_readme_symbols(docs: tuple[str, ...] = SNIPPET_DOCS) -> list[str]:
    vocabularies = {language: lock_vocabulary(language) for language in set(FENCE_LANGUAGE.values())}
    python_exports = python_module_exports((API_LOCKS / "python.txt").read_text(encoding="utf-8"))
    errors = []
    for relative in docs:
        for language, line, code in code_blocks((ROOT / relative).read_text(encoding="utf-8")):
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


def compile_go_quickstart(snippet: str) -> None:
    match = re.search(r"(?ms)^import\s*\(.*?^\)", snippet)
    if match is None:
        raise ValueError("README Go sample must use an import block")
    imports, body = match.group(0), snippet[match.end():].strip()
    source = ROOT / "sdks/go/tests/readme_quickstart_compile_test.go"
    if source.exists():
        raise ValueError(f"refusing to overwrite existing Go sample: {source}")
    source.write_text(
        "package tests\n\n" + imports + '\nimport "testing"\n\n'
        + "func TestReadmeQuickstartCompile(t *testing.T) {\n" + body + "\n}\n"
    )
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

BLOCK_LANGUAGES = ("python", "typescript", "go", "csharp", "java")
BLOCK_LANGUAGE_ALIASES = {"ts": "typescript", "cs": "csharp"}
BLOCK_TIMEOUT_SECONDS = 90


def all_blocks(language: str) -> list[tuple[str, int, str]]:
    """(document, starting line, code) of every block of `language` in the checked documents."""
    return [(relative, line, code) for relative in SNIPPET_DOCS
            for block_language, line, code in code_blocks((ROOT / relative).read_text(encoding="utf-8"))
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


def run_python_blocks(blocks: list[tuple[str, int, str]]) -> list[str]:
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
                       "OPENAI_API_KEY": "readme-check", "PYTHONPATH": str(ROOT / "sdks/python/src")}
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
        params = "client ish.IshClient" if re.search(r"\bclient\b", body) and not re.search(r"\bclient\s*(?:,\s*\w+\s*)?:?=", body) else ""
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
    if re.search(r"\bish\b", body) and not re.search(r"\b(?:var|IshClient)\s+(?:ish\b)", body):
        context += "        using var ish = IshClient.Open(new ClientOptions());\n"
    if re.search(r"\brequest\b", body) and not re.search(r"\b(?:var|AgentRunRequest)\s+request\b", body):
        context += "        var request = new AgentRunRequest { UserPrompt = \"go\" };\n"
    header = ["using System;", "using System.Threading;", "using System.Threading.Tasks;", "using Ish.Harness;"]
    header += [use for use in usings if use not in header]
    return ("#pragma warning disable\n" + "\n".join(header)
            + f"\n\ninternal static class ReadmeBlock{index}\n{{\n    internal static async Task CompileOnly()\n    {{\n"
            + context + "\n".join("        " + line for line in body.splitlines()) + "\n    }\n}\n")


def compile_csharp_blocks(blocks: list[tuple[str, int, str]]) -> None:
    written = []
    try:
        for index, (_relative, _line, code) in enumerate(blocks):
            source = ROOT / f"sdks/csharp/tests/ReadmeBlock{index}.cs"
            source.write_text(csharp_source(index, code), encoding="utf-8")
            written.append(source)
        done = run_tool(["dotnet", "build", "tests/Ish.Harness.Tests.csproj", "--nologo", "-v", "q"],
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
    directory = ROOT / "sdks/java/src/test/java/io/github/ishharness"
    written = []
    try:
        for index, (_relative, _line, code) in enumerate(blocks):
            source = directory / f"ReadmeBlock{index}.java"
            source.write_text(java_source(index, code), encoding="utf-8")
            written.append(source)
        done = run_tool(["mvn", "-q", "-U", "test-compile"], cwd=ROOT / "sdks/java", text=True, capture_output=True)
    finally:
        for source in written:
            source.unlink(missing_ok=True)
    if done.returncode != 0:
        where = {f"ReadmeBlock{index}.java": f"{relative}:{line}" for index, (relative, line, _) in enumerate(blocks)}
        errors = sorted({re.sub(r".*?(ReadmeBlock\d+\.java):\[(\d+),\d+\]", lambda m: where[m.group(1)] + f" (generated line {m.group(2)})", row)
                         for row in (done.stdout + done.stderr).splitlines() if "ERROR" in row and "ReadmeBlock" in row})
        _fail(errors or [(done.stdout + done.stderr)[-2000:]], "java")


BLOCK_CHECKS = {
    "python": run_python_blocks,
    "typescript": compile_typescript_blocks,
    "go": compile_go_blocks,
    "csharp": compile_csharp_blocks,
    "java": compile_java_blocks,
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
    symbol_errors = check_readme_symbols()
    if symbol_errors:
        raise ValueError("README snippets use symbols absent from the API locks (sdks/generator/api/*.txt):\n  "
                         + "\n  ".join(symbol_errors))
    print(f"PASS: README code blocks use only symbols in the API locks ({len(SNIPPET_DOCS)} documents)")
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
    require(snippets["Rust"], ("use ish_harness::{AgentHandlers, AgentRunRequest, ClientOptions, Error, IshClient, ModelConfig}", "IshClient::open(ClientOptions::default())", "ModelConfig::from_name(", "client.agent_run(request, AgentHandlers::default(), None)"), "Rust")
    require(snippets["Python"], ("from ish import AgentHandlers, AgentRunRequest, ClientOptions, IshClient", 'ModelConfig.from_name(', "IshClient.open_async(ClientOptions())", "await client.agent_run_async(request, AgentHandlers())"), "Python")
    require(snippets["TypeScript"], ('import { AgentHandlers, IshClient, ModelConfig } from "ish-harness"', "IshClient.open(", "ModelConfig.fromName(", "system_prompt:", "await client.agentRunAsync("), "TypeScript")
    require(snippets["Go"], ("ish.NewIshClient(", "ish.ModelConfig{}.FromName(", "client.AgentRun(ish.AgentRunRequest{", "SystemPrompt:", "UserPrompt:", "ish.AgentHandlers{}, nil)"), "Go")
    require(snippets["C#"], ("IshClient.Open(new ClientOptions())", "ModelConfig.FromName(", "client.AgentRun(new AgentRunRequest", "SystemPrompt ="), "C#")
    require(snippets["Java"], ("IshClient.open(new ClientOptions())", "ModelConfig.fromName(", "ish.agentRun(request, new AgentHandlers(), null)", "io.github.ishharness.AgentHandlers"), "Java")
    compile_rust_quickstart(snippets["Rust"])
    compile(snippets["Python"], "README Python quickstart", "exec")
    compile_typescript_quickstart(snippets["TypeScript"])
    compile_go_quickstart(snippets["Go"])
    compile_csharp_quickstart(snippets["C#"])
    compile_java_quickstart(snippets["Java"])

    source_expectations = {
        "sdks/csharp/ish/Agent.g.cs": ("public AgentRunResponse AgentRun(AgentRunRequest request, AgentHandlers handlers", "AgentStreamAsync("),
        "sdks/java/src/main/java/io/github/ishharness/IshClient.java": ("public final class IshClient", "public AgentRunResponse agentRun(", "public AgentStream agentStream("),
        "sdks/go/ish/agent.go": ("func (c IshClient) AgentRun(request AgentRunRequest, handlers AgentHandlers, cancellation *Cancellation)", "func (c IshClient) AgentStream("),
        "sdks/go/ish/client.go": ("func NewIshClient(options ClientOptions)",),
        "sdks/typescript/src/client.ts": ("export class IshClient", "async agentRunAsync(", "agentStream("),
        "sdks/python/src/ish/client.py": ("class IshClient:", "async def agent_run_async(", "def agent_stream("),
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
