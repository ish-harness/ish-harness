import importlib.util
import subprocess
import sys
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parents[1]


def test_a_runner_that_does_not_build_ends_the_run(monkeypatch):
    sys.path.insert(0, str(HERE))
    spec = importlib.util.spec_from_file_location("run_build_failure", HERE / "run.py")
    run = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(run)

    def broken(sdk, case=None):
        raise subprocess.CalledProcessError(101, ["cargo", "build"])

    monkeypatch.setattr(run, "command_for", broken)
    # SystemExit is not an Exception, so the per-case handler of run_cases does not turn it into one case's failure.
    with pytest.raises(SystemExit, match="rust conformance runner did not build"):
        run.built_command("rust", {"id": "any"})


def test_a_runner_is_built_before_the_working_directory_is_listed(monkeypatch, tmp_path):
    sys.path.insert(0, str(HERE))
    spec = importlib.util.spec_from_file_location("run_build_listing", HERE / "run.py")
    run = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(run)

    def builds(sdk, case=None):
        (tmp_path / "target").mkdir(exist_ok=True)  # what `go build` does in a checkout without one
        return [sys.executable, "-c", "raise SystemExit(7)"]

    for entry in run.ROOT.iterdir():  # a checkout without target/
        if entry.name != "target":
            (tmp_path / entry.name).symlink_to(entry)
    monkeypatch.setattr(run, "ROOT", tmp_path)
    monkeypatch.setattr(run, "command_for", builds)
    with pytest.raises(Exception) as failed:
        run.run_one("go", {"id": "any", "kind": "basic", "operation_sequence": []})
    assert "exited 7" in str(failed.value)
