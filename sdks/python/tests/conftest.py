"""The tests have a user's folder of their own: without a store given, a session goes to `<the user's data folder>/ish/sessions.db`,
which is never the one of whoever runs the tests."""

import os
import shutil
import tempfile
from pathlib import Path

import pytest

# pyright keeps its download in the user's cache folder
os.environ.setdefault(
    "PYRIGHT_PYTHON_CACHE_DIR", str(Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache")))

HOME = tempfile.mkdtemp(prefix="ish-test-home-")
# the variables the core finds the data folder with (macOS, Windows, Linux), and the one a user may name another with
os.environ.update(dict.fromkeys(("HOME", "USERPROFILE", "APPDATA", "XDG_DATA_HOME", "ISH_CONFIG_DIR"), HOME))
os.environ["XDG_CACHE_HOME"] = os.path.join(HOME, "cache")
# a key or endpoint of whoever runs the tests reaches no model provider
for name in (
    "OPENAI_API_KEY", "AZURE_AI_KEY", "ANTHROPIC_API_KEY", "GEMINI_API_KEY",
    "GOOGLE_API_KEY", "TYPESAFE_API_KEY", "JEV_API_KEY", "OPENAI_BASE_URL",
    "AZURE_AI_ENDPOINT", "ANTHROPIC_BASE_URL", "GEMINI_BASE_URL",
):
    os.environ.pop(name, None)


@pytest.fixture(autouse=True, scope="session")
def _working_folder():
    """A control plane started without a database keeps it, and its sessions, in the working folder."""
    previous = os.getcwd()
    os.chdir(HOME)
    yield
    os.chdir(previous)


def pytest_unconfigure():
    shutil.rmtree(HOME, ignore_errors=True)
