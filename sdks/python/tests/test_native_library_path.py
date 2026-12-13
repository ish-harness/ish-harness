import os
import subprocess
import sys

from ish import _native

# Importing ish loads no native library; IshClient(library_path) names the one the process loads, as the
# library path option of every other SDK's client does.
_SCRIPT = """
import sys
import ish
from ish import IshClient
client = IshClient(library_path=sys.argv[1])
print(client.abi_version["major"])
"""


def test_import_loads_no_library_and_the_client_takes_an_explicit_path():
    # The library this suite loads, found by the SDK's own lookup (ISH_NATIVE_LIBRARY, else the packaged library).
    library = _native.locate()
    env = {**os.environ, "ISH_NATIVE_LIBRARY": "/nonexistent/libish_core"}
    out = subprocess.run([sys.executable, "-c", _SCRIPT, library], env=env, capture_output=True, text=True, check=True)
    from ish._native import ABI_MAJOR

    assert out.stdout.split() == [str(ABI_MAJOR)]


def test_import_without_any_library_succeeds():
    env = {**os.environ, "ISH_NATIVE_LIBRARY": "/nonexistent/libish_core"}
    subprocess.run([sys.executable, "-c", "import ish"], env=env, check=True)
