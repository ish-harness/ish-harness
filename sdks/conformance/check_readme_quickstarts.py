#!/usr/bin/env python3
"""Catch README quickstart drift against the published SDK entry points."""

from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
README = ROOT / "README.md"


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
        subprocess.run(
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
        subprocess.run(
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
    source = ROOT / "sdks/go/readme_quickstart_compile_test.go"
    if source.exists():
        raise ValueError(f"refusing to overwrite existing Go sample: {source}")
    source.write_text(
        "package ish_test\n\n" + imports + '\nimport "testing"\n\n'
        + "func TestReadmeQuickstartCompile(t *testing.T) {\n" + body + "\n}\n"
    )
    try:
        subprocess.run(
            ["go", "test", "-run", "^$", "-count=1", "./..."],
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
        subprocess.run(
            ["dotnet", "build", "tests/Ish.Tests.csproj", "--nologo"],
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
        subprocess.run(["mvn", "-q", "test-compile"], cwd=ROOT / "sdks/java", check=True)
    finally:
        source.unlink(missing_ok=True)
        try:
            source.parent.rmdir()
        except OSError:
            pass


def main() -> int:
    snippets = {name: snippet_for(name) for name in
                ("Rust", "Python", "TypeScript", "Go", "C#", "Java")}
    require(snippets["Rust"], ("use ish_harness::{Agent, OpenAIModel};", "Agent::builder", ".instructions(", ".run("), "Rust")
    require(snippets["Python"], ("from ish import Agent, OpenAICompatibleModel", "instructions=", "await agent.run(", "agent.close()"), "Python")
    require(snippets["TypeScript"], ('import { Agent }', "instructions:", "await agent.run(", "agent.close()"), "TypeScript")
    require(snippets["Go"], ("ish.NewAgent(client)", "agent.Run(context.Background(), ish.AgentRunRequest{", "UserPrompt:"), "Go")
    require(snippets["C#"], ("new Agent(client, new AgentRunRequest", "agent.Run(\"", "SystemPrompt ="), "C#")
    require(snippets["Java"], ("new Agent(client, new IshClient.AgentRequest(", "agent.run(\"", "io.github.ishharness.Agent"), "Java")
    compile_rust_quickstart(snippets["Rust"])
    compile(snippets["Python"], "README Python quickstart", "exec")
    compile_typescript_quickstart(snippets["TypeScript"])
    compile_go_quickstart(snippets["Go"])
    compile_csharp_quickstart(snippets["C#"])
    compile_java_quickstart(snippets["Java"])

    source_expectations = {
        "sdks/csharp/Agent.cs": ("public sealed class Agent", "JsonElement Run(string prompt)", "StreamAsync("),
        "sdks/java/src/main/java/io/github/ishharness/Agent.java": ("public final class Agent", "JsonNode run(String prompt)", "JsonNode stream("),
        "sdks/go/client.go": ("func NewAgent(client *IshClient)", "func (a *Agent) Run(ctx context.Context, request AgentRunRequest)"),
        "sdks/typescript/src/index.ts": ("export class Agent", "async run(", "stream(\n    prompt: string"),
        "sdks/python/src/ish/primitives/agent.py": ("class Agent:", "async def run(", "async def stream("),
    }
    for relative, symbols in source_expectations.items():
        source = (ROOT / relative).read_text()
        for symbol in symbols:
            if symbol not in source:
                raise ValueError(f"README quickstart API is absent from {relative}: {symbol}")
    print("PASS: all six README quickstarts match current SDK entry points")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, ValueError) as error:
        print(f"FAIL: {error}", file=sys.stderr)
        raise SystemExit(1)
