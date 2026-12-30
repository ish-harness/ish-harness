"""Tests of scripts/own_home.py."""

from __future__ import annotations

import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path, PurePosixPath

sys.path.insert(0, str(Path(__file__).resolve().parent))
import own_home  # noqa: E402

USES_THE_STORE = """
import sys
sys.path.insert(0, sys.argv[1])
import os, own_home
folder = own_home.ish_folder(os.environ)
folder.mkdir(parents=True)
(folder / "sessions.db").write_text("")
"""


def run(*arguments: str, **variables: str) -> subprocess.CompletedProcess:
    script = str(Path(own_home.__file__))
    return subprocess.run([sys.executable, script, *arguments], env={**os.environ, **variables}, capture_output=True, text=True)


def program(text: str) -> list[str]:
    return ["--", sys.executable, "-c", text, str(Path(own_home.__file__).parent)]


class OwnHome(unittest.TestCase):
    def test_the_folder_is_the_one_the_core_uses(self) -> None:
        def folder(platform: str, **env: str) -> PurePosixPath:
            return PurePosixPath(own_home.ish_folder(env, platform).as_posix())

        self.assertEqual(folder("darwin", HOME="/h", XDG_DATA_HOME="/x"), PurePosixPath("/h/Library/Application Support/ish"))
        self.assertEqual(folder("win32", HOME="/h", APPDATA="/a", USERPROFILE="/u"), PurePosixPath("/a/ish"))
        self.assertEqual(folder("win32", HOME="/h", USERPROFILE="/u"), PurePosixPath("/u/AppData/Roaming/ish"))
        self.assertEqual(folder("linux", HOME="/h", XDG_DATA_HOME="/x"), PurePosixPath("/x/ish"))
        self.assertEqual(folder("linux", HOME="/h", XDG_DATA_HOME=""), PurePosixPath("/h/.local/share/ish"))

    def test_the_cache_folder_is_not_in_the_place_of_the_data_folder(self) -> None:
        # where the job supervisor is extracted: ish_caps::jobs::embedded::cache_root
        caches = {"win32": lambda env: Path(env["LOCALAPPDATA"]), "darwin": lambda env: Path(env["HOME"]) / "Library" / "Caches",
                  "linux": lambda env: Path(env["XDG_CACHE_HOME"])}
        for platform, cache in caches.items():
            env = own_home.variables("/h", platform)
            data = own_home.ish_folder(env, platform)
            extracted = cache(env) / "ish"
            self.assertNotEqual(extracted, data, platform)
            self.assertNotIn(data, extracted.parents, platform)

    def test_a_command_that_uses_the_store_fails_the_check(self) -> None:
        done = run(*program(USES_THE_STORE))
        self.assertEqual(done.returncode, 1, done)
        self.assertIn("sessions.db", done.stderr)

    def test_a_command_that_does_not_passes_with_its_own_status(self) -> None:
        self.assertEqual(run(*program("")).returncode, 0)
        self.assertEqual(run(*program("raise SystemExit(7)")).returncode, 7)

    def test_a_refused_store_fails_the_command_itself(self) -> None:
        done = run("--refuse", *program(USES_THE_STORE))
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("FileExistsError", done.stderr)

    def test_without_a_command_the_folder_of_the_user_is_looked_at(self) -> None:
        with tempfile.TemporaryDirectory() as home:
            self.assertEqual(run(**own_home.variables(home)).returncode, 0)
            own_home.ish_folder(own_home.variables(home)).mkdir(parents=True)
            self.assertEqual(run(**own_home.variables(home)).returncode, 1)

    def test_wrong_arguments_are_told(self) -> None:
        self.assertEqual(run("cargo", "test").returncode, 2)
        self.assertEqual(run("--").returncode, 2)


if __name__ == "__main__":
    unittest.main()
