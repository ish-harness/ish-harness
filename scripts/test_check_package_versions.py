#!/usr/bin/env python3
"""Tests of scripts/check_package_versions.py (run: python3 -m unittest -v scripts/test_check_package_versions.py)."""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_package_versions as versions  # noqa: E402


def tree(root: Path, *, crate_version: str = "version.workspace = true", pin: str = "0.2.1", python: str = 'dynamic = ["version"]',
         init: str = "0.2.1", locked: str = "") -> None:
    (root / "crates/a").mkdir(parents=True)
    (root / "crates/b").mkdir(parents=True)
    (root / "Cargo.toml").write_text('[workspace]\nmembers = ["crates/*"]\n[workspace.package]\nversion = "0.2.1"\n')
    (root / "crates/a/Cargo.toml").write_text(f'[package]\nname = "a"\n{crate_version}\n')
    (root / "crates/b/Cargo.toml").write_text(f'[package]\nname = "b"\nversion.workspace = true\n[dependencies]\na = {{ version = "{pin}", path = "../a" }}\n')
    (root / "sdks/python/src/ish").mkdir(parents=True)
    (root / "sdks/python/pyproject.toml").write_text(f'[project]\nname = "ish-harness"\n{python}\n[tool.hatch.version]\npath = "src/ish/__init__.py"\n')
    (root / "sdks/python/src/ish/__init__.py").write_text(f'__version__ = "{init}"\n')
    (root / "sdks/python/uv.lock").write_text(f'version = 1\n[[package]]\nname = "ish-harness"\n{locked}source = {{ editable = "." }}\n')


class Versions(unittest.TestCase):
    def check(self, **changes) -> list[str]:
        with tempfile.TemporaryDirectory() as name:
            root = Path(name)
            tree(root, **changes)
            return versions.crate_problems(root, "0.2.1") + versions.python_problems(root, "0.2.1")

    def test_a_tree_on_the_workspace_version_passes(self):
        self.assertEqual(self.check(), [])

    def test_a_version_written_anywhere_else_fails(self):
        self.assertEqual(len(self.check(crate_version='version = "0.2.1"')), 1)
        self.assertEqual(len(self.check(pin="0.2.0")), 1)
        self.assertEqual(len(self.check(python='version = "0.2.1"')), 1)
        self.assertEqual(len(self.check(init="0.2.0")), 1)
        self.assertEqual(len(self.check(locked='version = "0.2.0"\n')), 1)


if __name__ == "__main__":
    unittest.main()
