"""The sibling-repository check gives a docs block nothing of its own, and finds programs on every system."""

import importlib.util
import os
from pathlib import Path


def load():
    path = Path(__file__).resolve().parents[1] / "verify_siblings.py"
    spec = importlib.util.spec_from_file_location("verify_siblings_portable", path)
    gate = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(gate)
    return gate


def test_a_block_that_names_client_is_checked_as_written():
    gate = load()
    sources = [gate.go_source("fmt.Println(client)")]
    for lang, maker in (("csharp", gate.cs_source), ("java", gate.java_source)):
        sources.append(maker(gate.Block(Path("page.md"), 1, lang, "client.run();", "run")))
    for source in sources:
        assert "IshClient" not in source and "ClientOptions" not in source, source


def test_paths_follow_the_system(monkeypatch, tmp_path):
    gate = load()
    assert gate.classpath("a", "b") == f"a{os.pathsep}b"
    monkeypatch.setattr(gate.sys, "platform", "win32")
    assert Path(gate.venv_python(tmp_path)) == tmp_path / "Scripts" / "python.exe"
    monkeypatch.setattr(gate.sys, "platform", "linux")
    assert Path(gate.venv_python(tmp_path)) == tmp_path / "bin" / "python"


def test_a_program_is_found_on_the_path_given_to_it(tmp_path):
    gate = load()
    tool = tmp_path / ("tool.cmd" if os.name == "nt" else "tool")
    tool.write_text("")
    tool.chmod(0o755)
    assert Path(gate.program("tool", str(tmp_path))).name.lower() == tool.name
    assert gate.program("no-such-tool", str(tmp_path)) == "no-such-tool"
