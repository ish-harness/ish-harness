"""README snippets may only use symbols the SDK API locks declare (check_readme_quickstarts.py, symbol layer)."""

from __future__ import annotations

import importlib.util
import sys
from pathlib import Path

import pytest

CONFORMANCE = Path(__file__).resolve().parents[1]


def load():
    spec = importlib.util.spec_from_file_location("check_readme_quickstarts", CONFORMANCE / "check_readme_quickstarts.py")
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules["check_readme_quickstarts"] = module
    spec.loader.exec_module(module)
    return module


def check(language: str, code: str) -> list[str]:
    gate = load()
    exports = gate.python_module_exports((gate.API_LOCKS / "python.txt").read_text(encoding="utf-8"))
    return gate.check_snippet(code, language, gate.lock_vocabulary(language), exports)


def test_repository_readmes_pass() -> None:
    assert load().check_readme_symbols() == []


def test_symbols_only_mode_passes() -> None:
    assert load().main(["--symbols-only"]) == 0


@pytest.mark.parametrize(
    ("language", "code", "symbol"),
    [
        ("go", 'store, err := ish.NewContextStoreWithPersistence(client, "", ps, "ns")', "NewContextStoreWithPersistence"),
        ("go", 'name := ish.StringPtr("gpt-4o-mini")', "StringPtr"),
        ("csharp", 'var tools = new LegacyContextTools(context, "doc").GetTools("reviewer");', "LegacyContextTools"),
        ("csharp", 'var text = LegacyPromptMarker.Mark(client, "x");', "LegacyPromptMarker"),
        ("java", 'LegacyWorkflow workflow = new LegacyWorkflow(ish, "wf", store);', "LegacyWorkflow"),
        ("python", 'agent = Agent(name="a", no_such_option=1)', "no_such_option"),
        ("python", "agent.run_blocking('x')", "run_blocking"),
        ("typescript", 'const agent = new Agent();\nawait agent.runSync("x");', "runSync"),
        ("typescript", 'await agent.run("x", { notAnOption: 1 });', "notAnOption"),
    ],
)
def test_removed_symbol_fails(language: str, code: str, symbol: str) -> None:
    assert f"unknown symbol `{symbol}`" in check(language, code)


def test_removed_imports_fail() -> None:
    assert any("not exported by ish" in p for p in check("python", "from ish import Agent, NoSuchThing\n"))
    assert any("not exported" in p for p in check("typescript", 'import { Agent, NoSuchThing } from "ish-harness";\n'))
    go_root = 'import (\n    "github.com/ish-harness/ish-harness/sdks/go"\n)\nclient, err := ish.NewClient("")\n'
    assert any("removed root package" in p for p in check("go", go_root))


def test_current_symbols_pass() -> None:
    assert check("go", 'client, err := ish.OpenIshClient(ish.ClientOptions{})\n_ = client\n_ = err') == []
    assert check("csharp", "using var client = IshClient.Open(new ClientOptions());") == []
    assert check("python", 'from ish import AgentRunRequest, ClientOptions, IshClient\nclient = IshClient.open(ClientOptions())\nclient.close()\n') == []
    assert check("typescript", 'import { IshClient } from "ish-harness";\nconst client = IshClient.open({});\nclient.close();\n') == []


def test_strings_comments_and_declarations_are_ignored() -> None:
    code = '// RemovedThing is mentioned only in a comment\nvar label = "RemovedThing";\nvar mine = 1;\nConsole.WriteLine(mine);'
    assert check("csharp", code) == []
    assert check("python", 'def helper(x, y=2):\n    return x\n# old_api()\nprint(helper(1), f"{1}")\n') == []


def test_code_blocks_only_take_checked_languages() -> None:
    text = "```sh\nish.Gone()\n```\n\n```go\nish.NewClient(\"\")\n```\n"
    assert [(language, line) for language, line, _ in load().code_blocks(text)] == [("go", 5)]
