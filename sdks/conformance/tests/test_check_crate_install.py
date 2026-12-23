"""The install check builds what a user builds, and fails for an `ish` that does not run the command it was given."""

from __future__ import annotations

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import check_crate_install as gate

# Asks the stub model as `ish code run` does, and prints a result; `{act}` handles the command of the tool call.
STUB = """\
#!{python}
import json, subprocess, sys, urllib.request
option = lambda name: sys.argv[sys.argv.index(name) + 1]
messages, seen = [], ""
while True:
    body = json.dumps({{"messages": messages}}).encode()
    reply = json.load(urllib.request.urlopen(option("--base-url") + "/chat/completions", body))["choices"][0]["message"]
    messages.append(reply)
    if "tool_calls" not in reply:
        break
    command = json.loads(reply["tool_calls"][0]["function"]["arguments"])["command"]
    {act}
open(option("--trajectory"), "w").write(seen)
print(json.dumps({{"answer": reply["content"], "warnings": {warnings}}}))
"""
RUNS_IT = 'seen = subprocess.check_output(["bash", "-c", command], text=True)'


def run(folder: Path, act: str, warnings: str = "[]") -> None:
    ish = folder / "ish"
    ish.write_text(STUB.format(python=sys.executable, act=act, warnings=warnings))
    ish.chmod(0o755)
    gate.run_a_bash_call(ish, folder)


posix = pytest.mark.skipif(sys.platform == "win32", reason="the stand-in for ish is a script with a `#!` line")


@posix
def test_an_ish_that_runs_the_command_passes(tmp_path: Path) -> None:
    run(tmp_path, RUNS_IT)


@posix
@pytest.mark.parametrize(
    ("act", "warnings", "message"),
    [
        ("seen = command", "[]", "the installed ish runs the command"),
        ('open("proof.txt", "w").write(command)', "[]", "the installed ish runs the command"),
        (f'{RUNS_IT}; seen = ""', "[]", "the output of the command goes back to the model"),
        (RUNS_IT, '["no job supervisor"]', "job supervisor"),
        ("sys.exit(1)", "[]", "exit status 1"),
    ],
)
def test_an_ish_that_does_not_run_it_fails(tmp_path: Path, act: str, warnings: str, message: str) -> None:
    with pytest.raises(SystemExit, match=f"FAIL: .*{message}"):
        run(tmp_path, act, warnings)


def test_the_install_gets_no_setting_of_this_repository(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    """The environment and the options of the `cargo install` that the check runs."""
    seen: dict = {}

    def record(command: list[str], **options: object) -> None:
        seen.update(command=command, environment=options["env"])
        raise KeyboardInterrupt  # nothing after the install matters here

    crate = {"name": "ish-cli", "version": "1.0.0", "id": "a", "publish": None}
    monkeypatch.setattr(gate, "cargo_metadata", lambda: {"packages": [crate], "workspace_members": ["a"]})
    monkeypatch.setattr(gate, "pack", lambda names, folder: {name: folder / name for name in names})
    monkeypatch.setattr(gate, "run", record)
    monkeypatch.setenv("ISH_PORTABLE_SUPERVISOR", "1")
    monkeypatch.setenv("CARGO_HOME", "kept")
    with pytest.raises(KeyboardInterrupt):
        gate.check(tmp_path, tmp_path / "target")
    assert seen["command"][:2] == ["cargo", "install"] and "--locked" not in seen["command"]
    assert not [name for name in seen["environment"] if name.startswith("ISH_")]
    assert seen["environment"]["CARGO_HOME"] == "kept"
