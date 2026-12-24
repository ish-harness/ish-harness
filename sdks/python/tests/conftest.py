"""The tests have a user's folder of their own: without a store given, a session goes to `<the user's data folder>/ish/sessions.db`,
which is never the one of whoever runs the tests."""

import os
import shutil
import tempfile
from pathlib import Path

# pyright keeps its download in the user's cache folder
os.environ.setdefault(
    "PYRIGHT_PYTHON_CACHE_DIR", str(Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache")))

HOME = tempfile.mkdtemp(prefix="ish-test-home-")
# the variables the core finds the data folder with (macOS, Windows, Linux), and the one a user may name another with
os.environ.update(dict.fromkeys(("HOME", "USERPROFILE", "APPDATA", "XDG_DATA_HOME", "ISH_CONFIG_DIR"), HOME))


def pytest_unconfigure():
    shutil.rmtree(HOME, ignore_errors=True)
