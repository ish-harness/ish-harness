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
    # 0.2.0 has no client: an agent is a value built from its members, and `run` is a method of it.
    assert check("go", 'agent := ish.Agent{Model: "openai:gpt-4o"}\nresult, err := agent.Run("hi")\n_ = result\n_ = err') == []
    assert check("csharp", 'var agent = new Agent { Model = "openai:gpt-4o" };\nvar result = agent.Run("hi");') == []
    assert check("python", 'from ish import Agent\nagent = Agent(model="openai:gpt-4o")\nagent.run("hi")\n') == []
    assert check("typescript", 'import { Agent } from "ish-harness";\nconst agent = new Agent({ model: "openai:gpt-4o" });\nagent.run("hi");\n') == []


def test_the_removed_client_fails() -> None:
    assert "unknown symbol `IshClient`" in check("csharp", "using var client = IshClient.Open(new ClientOptions());")
    assert "unknown symbol `ClientOptions`" in check("python", "from ish import ClientOptions\n") or any("ClientOptions" in p for p in check("python", "from ish import ClientOptions\n"))


def test_strings_comments_and_declarations_are_ignored() -> None:
    code = '// RemovedThing is mentioned only in a comment\nvar label = "RemovedThing";\nvar mine = 1;\nConsole.WriteLine(mine);'
    assert check("csharp", code) == []
    assert check("python", 'def helper(x, y=2):\n    return x\n# old_api()\nprint(helper(1), f"{1}")\n') == []


def test_code_blocks_only_take_checked_languages() -> None:
    text = "```sh\nish.Gone()\n```\n\n```go\nish.NewClient(\"\")\n```\n"
    assert [(language, line) for language, line, _ in load().code_blocks(text)] == [("go", 5)]


def test_repository_prose_passes() -> None:
    assert load().check_prose() == []


def prose(tmp_path: Path, text: str) -> list[str]:
    (tmp_path / "doc.md").write_text(text, encoding="utf-8")
    return load().check_prose(("doc.md",), tmp_path)


def test_a_removed_name_in_prose_fails(tmp_path: Path) -> None:
    assert any("open_storage_connector" in p for p in prose(tmp_path, "Use `open_storage_connector` to open one.\n"))
    assert prose(tmp_path, "Use `open_persistence_connector` to open one.\n") == []


def test_a_name_in_another_languages_table_cell_fails(tmp_path: Path) -> None:
    table = "| Concern | Python | Go | Rust |\n| --- | --- | --- | --- |\n| Errors | `IshError` | `Error` | `{rust}` |\n"
    # `IshError` is in the lock of every SDK now; a Go-only package function in the Rust cell is the other language's name
    assert any("`NewCancellation` is not in the API lock of rust" in p for p in prose(tmp_path, table.format(rust="NewCancellation")))
    assert prose(tmp_path, table.format(rust="IshError")) == []
    assert prose(tmp_path, table.format(rust="Error")) == []
    rows = "| Language | Constructor |\n| --- | --- |\n| Go | `{go}` |\n| Rust | `{rust}` |\n"
    assert any("CreateControlPlaneServer" in p for p in prose(tmp_path, rows.format(go="ish.CreateControlPlaneServer(client, request)", rust="ControlPlaneServer")))
    assert any("`NewCancellation` is not in the API lock of rust" in p for p in prose(tmp_path, rows.format(go="ControlPlaneServer", rust="NewCancellation")))
    assert prose(tmp_path, rows.format(go="ControlPlaneServer", rust="Workflow")) == []


def test_shell_blocks_that_run_sdk_code_are_python_blocks() -> None:
    text = 'Run:\n\n```bash\nuv run python -c "import ish; ish.crypto_info()"\npip install ish-harness\n```\n'
    assert [(language, code) for language, _line, code in load().code_blocks(text)] == [("python", "import ish; ish.crypto_info()")]


def test_rust_and_c_fragments_are_wrapped_to_compile() -> None:
    gate = load()
    assert "fn main()" in gate.rust_source('let client = IshClient::open(ClientOptions::default())?;')
    assert gate.rust_source("fn main() {}\n") == "fn main() {}\n"
    assert "int main(void)" in gate.c_source('char *out = ish_ffi_call("x", "{}");\nish_ffi_free(out);')
    assert [language for language, _line, _code in gate.code_blocks("```rust\nfn main() {}\n```\n\n```c\nint main(void) { return 0; }\n```\n")] == ["rust", "c"]


def test_a_go_quickstart_that_is_a_program_is_built_as_one_and_a_fragment_is_wrapped() -> None:
    gate = load()
    program = 'package main\n\nimport "fmt"\n\nfunc main() {\n\tfmt.Println("x")\n}\n'
    assert gate.go_is_program(program)
    assert not gate.go_is_program('import (\n\t"fmt"\n)\n\nfmt.Println("x")\n')
    assert not gate.go_is_program('package main\nfunc helper() {}\n')  # no func main
    wrapped = gate.go_test_source('import (\n\t"fmt"\n)\n\nfmt.Println("x")\n')
    assert wrapped.startswith("package tests") and "func TestReadmeQuickstartCompile" in wrapped
    try:
        gate.go_test_source("fmt.Println(1)\n")
    except ValueError:
        pass
    else:
        raise AssertionError("a fragment without an import block must be refused")
