"""The crates.io publish order is computable for the real workspace."""

from __future__ import annotations

import http.client
import io
import json
import subprocess
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import publish_crates  # noqa: E402


def test_an_upload_that_reached_crates_io_is_not_tried_again(monkeypatch, capsys):
    """crates.io took the upload and the answer was lost: cargo fails, and the registry has the version."""
    uploads: list[str] = []

    def cargo_publish(command, **_options):
        uploads.append(command[-1])
        return subprocess.CompletedProcess(command, 101)

    packages = {name: {"version": "1.0.0"} for name in ("first", "second")}
    monkeypatch.setattr(publish_crates, "workspace_packages", lambda: (packages, {"first": set(), "second": {"first"}}))
    monkeypatch.setattr(publish_crates, "version_on_registry", lambda name, _version: name in uploads)
    monkeypatch.setattr(publish_crates.subprocess, "run", cargo_publish)
    monkeypatch.setattr(publish_crates.time, "sleep", lambda _seconds: None)
    monkeypatch.setattr(sys, "argv", ["publish_crates.py"])
    monkeypatch.setenv("CARGO_REGISTRY_TOKEN", "not-a-token")
    assert publish_crates.main() == 0
    assert uploads == ["first", "second"]


def test_a_dev_dependency_with_a_version_is_published_first(monkeypatch):
    """It stays in the published manifest, so `cargo publish` of its dependent must find it on crates.io."""

    def package(name, *dependencies):
        return {"name": name, "id": name, "publish": None, "dependencies": list(dependencies)}

    def dependency(name, kind=None, req="^1.0.0"):
        return {"name": name, "kind": kind, "req": req, "path": f"/w/{name}"}

    packages = [
        package("early", dependency("late", "dev"), dependency("early", "dev", "*")),
        package("middle"),
        package("late", dependency("middle")),
    ]
    metadata = json.dumps({"workspace_members": [each["id"] for each in packages], "packages": packages})
    monkeypatch.setattr(
        publish_crates.subprocess, "run", lambda command, **_options: subprocess.CompletedProcess(command, 0, metadata)
    )
    _, order = publish_crates.workspace_packages()
    assert list(order) == ["middle", "late", "early"]


@pytest.mark.parametrize(
    "broken", [ConnectionResetError(), http.client.IncompleteRead(b"half"), b'{"version": {'], ids=["reset", "incomplete", "cut"]
)
def test_a_broken_off_answer_from_crates_io_is_asked_again_and_never_read_as_absent(monkeypatch, broken):
    class Answer(io.BytesIO):
        def read(self, *_):
            if isinstance(broken, bytes):
                return broken
            raise broken

    asked: list[str] = []
    answers = [Answer()]

    def urlopen(request, **_options):
        asked.append(request.full_url)
        return answers.pop(0) if answers else io.BytesIO(b'{"version": {"yanked": false}}')

    monkeypatch.setattr(publish_crates.urllib.request, "urlopen", urlopen)
    monkeypatch.setattr(publish_crates.time, "sleep", lambda _seconds: None)
    assert publish_crates.version_on_registry("name", "1.0.0") is True
    assert len(asked) == 2

    answers[:] = [Answer() for _ in range(5)]
    with pytest.raises(RuntimeError, match="lookup failed"):
        publish_crates.version_on_registry("name", "1.0.0")


def test_every_publishable_crate_has_a_place_in_the_publish_order():
    packages, order = publish_crates.workspace_packages()
    assert set(order) == set(packages)
    seen: set[str] = set()
    for name, needs in order.items():
        assert needs <= seen, f"{name} is published before {sorted(needs - seen)}"
        seen.add(name)


def test_a_crate_never_waits_for_itself():
    _, order = publish_crates.workspace_packages()
    for name, needs in order.items():
        assert name not in needs
