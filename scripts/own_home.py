#!/usr/bin/env python3
"""A user's folder of their own for tests, and the check that no test used another.

Without a store given, ish keeps sessions, and the records of their sandboxes, in `<the user's data folder>/ish`. A test never goes there:
the folder belongs to whoever runs the tests, and through it one test changes another.

  own_home.py                 fail if `<the user's data folder>/ish` exists: for CI, after the tests, where nobody has used ish
  own_home.py -- COMMAND...   run COMMAND with an empty user's folder and fail if it left `<the user's data folder>/ish` there: for a
                              machine whose user has sessions. With --refuse a file is in the place of that folder, so the tests that use
                              it fail and name themselves.

Exit status: 0 the folder is untouched, 1 it is not, 2 wrong arguments; else the status of COMMAND.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
from collections.abc import Mapping
from pathlib import Path

# What ish_data_plane::paths::user_data_dir reads (macOS, Windows, Linux), and the folder a user may name in its place for some of the data.
VARIABLES = ("HOME", "USERPROFILE", "APPDATA", "XDG_DATA_HOME", "ISH_CONFIG_DIR")

# The folders of the tools a test run starts, with their places in the home folder: they stay where they are.
TOOLS = {
    "CARGO_HOME": ".cargo", "RUSTUP_HOME": ".rustup", "GOPATH": "go", "npm_config_cache": ".npm", "NUGET_PACKAGES": ".nuget/packages",
    "DOTNET_CLI_HOME": "", "UV_CACHE_DIR": ".cache/uv", "PYRIGHT_PYTHON_CACHE_DIR": ".cache",
}


def variables(home: str | os.PathLike[str]) -> dict[str, str]:
    """The variables that make `home` the user's folder of a process and of the ones it starts."""
    return dict.fromkeys(VARIABLES, str(home))


def ish_folder(env: Mapping[str, str], platform: str = sys.platform) -> Path:
    """`<the user's data folder>/ish` of a process with the variables `env`."""
    home = Path(env.get("HOME", ""))
    if platform == "darwin":
        return home / "Library" / "Application Support" / "ish"
    if platform == "win32":
        return Path(env["APPDATA"]) / "ish" if "APPDATA" in env else Path(env.get("USERPROFILE", "")) / "AppData" / "Roaming" / "ish"
    return Path(env.get("XDG_DATA_HOME") or home / ".local" / "share") / "ish"


def tool_folders(env: Mapping[str, str]) -> dict[str, str]:
    kept = {name: env.get(name) or str(Path.home() / place) for name, place in TOOLS.items()}
    if go := shutil.which("go"):
        asked = subprocess.run([go, "env", "GOCACHE", "GOMODCACHE"], capture_output=True, text=True, check=True).stdout.splitlines()
        kept.update(zip(("GOCACHE", "GOMODCACHE"), asked))
    return kept


def left_in(folder: Path) -> list[str]:
    """What is in `folder`, or in its place; empty when nothing is there."""
    if not folder.exists():
        return []
    return [str(folder), *sorted(str(path) for path in folder.rglob("*"))]


def report(left: list[str]) -> int:
    if not left:
        print("no test used the user's data folder of ish")
        return 0
    print("a test used the user's data folder of ish: give it a store or a home folder of its own", *left[:20], sep="\n  ", file=sys.stderr)
    if len(left) > 20:
        print(f"  and {len(left) - 20} more", file=sys.stderr)
    return 1


def main(arguments: list[str]) -> int:
    if not arguments:
        return report(left_in(ish_folder(os.environ)))
    refuse = arguments[0] == "--refuse"
    if arguments[refuse:refuse + 1] != ["--"] or not arguments[refuse + 1:]:
        print(__doc__, file=sys.stderr)
        return 2
    with tempfile.TemporaryDirectory(prefix="ish-own-home-", ignore_cleanup_errors=True) as home:
        env = {**os.environ, **tool_folders(os.environ), **variables(home)}
        del env["ISH_CONFIG_DIR"]
        folder = ish_folder(env)
        if refuse:
            folder.parent.mkdir(parents=True, exist_ok=True)
            folder.write_text("no test comes here\n")
        command = arguments[refuse + 1:]
        status = subprocess.run([shutil.which(command[0]) or command[0], *command[1:]], env=env).returncode
        return status if refuse else (report(left_in(folder)) or status)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
