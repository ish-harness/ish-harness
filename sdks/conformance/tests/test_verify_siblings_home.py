"""What the sibling check and the tour start never sees the caller's user folder."""

import importlib.util
import json
import os
import sys
from pathlib import Path

import pytest

CONFORMANCE = Path(__file__).resolve().parents[1]
PROBE = "import json, os; print(json.dumps({k: os.environ.get(k) for k in (*%r, 'CARGO_HOME', 'RUSTUP_HOME')}))"


def load(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


def check(gate, seen: list[dict]) -> None:
    for name in gate.own_home.VARIABLES:
        assert seen[0][name] and seen[0][name] != os.environ.get(name), name
        assert seen[0][name] != seen[1][name], f"{name}: two programs share a folder"
    assert seen[0]["CARGO_HOME"] == os.environ.get("CARGO_HOME", str(Path.home() / ".cargo"))
    assert seen[0]["RUSTUP_HOME"] == os.environ.get("RUSTUP_HOME", str(Path.home() / ".rustup"))


@pytest.mark.parametrize("tool", ["verify_siblings", "run_tour"])
def test_a_program_it_starts_has_a_home_of_its_own(tool, tmp_path):
    path = CONFORMANCE / ("tour/run_tour.py" if tool == "run_tour" else "verify_siblings.py")
    gate = load(f"{tool}_home", path)
    command = [sys.executable, "-c", PROBE % (gate.own_home.VARIABLES,)]
    seen = []
    for _ in range(2):
        if tool == "run_tour":
            out = gate.sh(command, tmp_path, dict(os.environ)).stdout
        else:
            ctx = gate.Ctx(tmp_path / "work", ["python"])
            out = gate.run(ctx, "probe", command, tmp_path)[1]
        seen.append(json.loads(out))
    check(gate, seen)
