"""The crates.io publish order is computable for the real workspace."""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import publish_crates  # noqa: E402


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
