"""The sibling-repository check fails when it finds nothing to check."""

import importlib.util
from pathlib import Path
from types import SimpleNamespace


def load():
    path = Path(__file__).resolve().parents[1] / "verify_siblings.py"
    spec = importlib.util.spec_from_file_location("verify_siblings_empty", path)
    gate = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(gate)
    return gate


def test_docs_with_no_block_of_a_language_fail(tmp_path):
    gate = load()
    ctx = gate.Ctx(tmp_path / "work", ["python", "go"])
    docs = tmp_path / "docs"
    docs.mkdir()
    (docs / "page.md").write_text("# Page\n\nNo code here.\n")
    gate.check_docs(ctx, "site", docs, tmp_path, SimpleNamespace(server_address=("127.0.0.1", 1)))
    assert ctx.results[("site", "python")]["blocks"][0] is False
    assert ctx.results[("site", "go")]["blocks"][0] is False
    assert gate.print_table(ctx) is False


def test_examples_with_no_example_fail(tmp_path):
    gate = load()
    ctx = gate.Ctx(tmp_path / "work", ["python"])
    examples = SimpleNamespace(ctx=ctx, names=[], runners={"python": []}, root=tmp_path)
    gate.Examples.run_all(examples)
    assert ctx.results[("examples", "python")]["run"][0] is False
