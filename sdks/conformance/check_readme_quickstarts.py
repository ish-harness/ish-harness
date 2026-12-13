#!/usr/bin/env python3
"""Catch README quickstart drift against the published SDK entry points.

Two layers:

1. Symbol check (no toolchain needed; ``--symbols-only`` runs only this): every Go, C#, Java, Python and TypeScript
   code block in the root README, ``sdks/README.md`` and the per-SDK READMEs may only name SDK symbols that exist in
   the API lock of its language (``sdks/generator/api/<lang>.txt``). A snippet that still uses a removed type, method,
   field, keyword argument or import fails. Names from the language's standard library are listed in ``STDLIB``;
   names the snippet declares itself are accepted.
2. Compile check: the six root-README quickstarts are compiled against the current SDKs.
"""

from pathlib import Path
import re
import shutil
import subprocess
import sys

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


def main(argv: list[str] | None = None) -> int:
    argv = sys.argv[1:] if argv is None else argv
    symbol_errors = check_readme_symbols()
    if symbol_errors:
        raise ValueError("README snippets use symbols absent from the API locks (sdks/generator/api/*.txt):\n  "
                         + "\n  ".join(symbol_errors))
    print(f"PASS: README code blocks use only symbols in the API locks ({len(SNIPPET_DOCS)} documents)")
    if "--symbols-only" in argv:
        return 0
    snippets = {name: snippet_for(name) for name in
                ("Rust", "Python", "TypeScript", "Go", "C#", "Java")}
    require(snippets["Rust"], ("use ish_harness::{Agent, OpenAIModel};", "Agent::builder", ".instructions(", ".run("), "Rust")
    require(snippets["Python"], ("from ish import Agent", '"provider": "openai_chat"', "instructions=", "await agent.run_async("), "Python")
    require(snippets["TypeScript"], ('import { Agent, IshClient }', "instructions:", "await agent.runAsync("), "TypeScript")
    require(snippets["Go"], ("ish.NewClient(", "ish.NewAgent(client, ish.AgentRequest{", "SystemPrompt:", "agent.Run(context.Background(), \""), "Go")
    require(snippets["C#"], ("new Agent(client, new AgentRequest", "agent.Run(\"", "SystemPrompt ="), "C#")
    require(snippets["Java"], ("new Agent(ish, request)", "new IshClient()", "agent.run()", "io.github.ishharness.Agent"), "Java")
    compile_rust_quickstart(snippets["Rust"])
    compile(snippets["Python"], "README Python quickstart", "exec")
    compile_typescript_quickstart(snippets["TypeScript"])
    compile_go_quickstart(snippets["Go"])
    compile_csharp_quickstart(snippets["C#"])
    compile_java_quickstart(snippets["Java"])

    source_expectations = {
        "sdks/csharp/ish/Agent.g.cs": ("public sealed class Agent", "JsonElement Run(string prompt", "StreamAsync("),
        "sdks/java/src/main/java/io/github/ishharness/Agent.java": ("public final class Agent", "JsonNode run()", "IshClient.AgentStream stream("),
        "sdks/go/ish/agent_gen.go": ("func NewAgent(client *Client, request AgentRequest)", "func (a *Agent) Run(ctx context.Context, prompt string)", "type AgentRequest struct"),
        "sdks/go/ish/client_gen.go": ("func NewClient(libraryPath string)",),
        "sdks/typescript/src/index.ts": ("export class Agent", "async runAsync(", "streamAsync(prompt: string"),
        "sdks/python/src/ish/primitives/agent.py": ("class Agent:", "async def run_async(", "def stream_async("),
    }
    for relative, symbols in source_expectations.items():
        source = (ROOT / relative).read_text()
        for symbol in symbols:
            if symbol not in source:
                raise ValueError(f"README quickstart API is absent from {relative}: {symbol}")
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
