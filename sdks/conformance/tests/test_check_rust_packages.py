"""Which dependencies order and restrict the publishable crates."""

from __future__ import annotations

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import check_rust_packages as gate


def dependency(name: str, kind: str | None, req: str, path: str | None = "/w/x") -> dict:
    return {"name": name, "kind": kind, "req": req, "path": path}


@pytest.mark.parametrize(
    ("entry", "counted"),
    [
        (dependency("a", None, "^1.0.0"), True),
        (dependency("a", None, "*"), True),
        (dependency("a", "build", "*"), True),
        (dependency("a", "dev", "^1.0.0"), True),
        (dependency("a", "dev", "*"), False),
        (dependency("serde", None, "^1.0.0", path=None), False),
    ],
)
def test_only_a_dev_dependency_without_a_version_is_left_out(entry: dict, counted: bool) -> None:
    assert gate.published_dependencies({"dependencies": [entry]}, {"a"}) == ({"a"} if counted else set())
