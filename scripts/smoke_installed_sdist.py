#!/usr/bin/env python3
"""Install the Python source distribution into a fresh virtual environment and run an agent from it (standard library only).

    python3 scripts/smoke_installed_sdist.py dist/ish_harness-<version>.tar.gz path/to/libish_core.<so|dylib|dll>

The sdist is the pure-Python SDK without libish_core: an install from it finds the library through ISH_NATIVE_LIBRARY. This
creates a virtual environment in a temporary folder (stdlib venv, with pip), installs the sdist with pip (pip builds the
package from the sdist itself; only the build backend hatchling comes from the index, the package has no runtime
dependencies) and, in that environment with ISH_NATIVE_LIBRARY=<library>, requires:

  * `ish` is imported from the new environment's site-packages, with no library bundled next to it;
  * libish_core is the given library and its ABI is the one the SDK was generated against;
  * an Agent whose model_handler returns a fixed ModelResponse answers with that text (as sdks/c/scripts/smoke_installed_wheel.py).

Any other outcome fails with a message; each step has a timeout (--timeout seconds, default 300).
"""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
import tempfile
import venv
from pathlib import Path

ANSWER = "installed sdist works"

CHECK = r"""
import asyncio, os, sys, sysconfig
from pathlib import Path

expected_library = Path(sys.argv[1]).resolve()
answer = sys.argv[2]

def under(path, parent):
    try:
        path.relative_to(parent)
        return True
    except ValueError:
        return False

import ish
from ish import Agent, _kernel
from ish.types import ModelResponse
from ish._kernel import ABI_MAJOR, ABI_MINOR

roots = {Path(sysconfig.get_paths()[k]).resolve() for k in ("purelib", "platlib")}
prefix = Path(sys.prefix).resolve()
package = Path(ish.__file__).resolve()
if not any(under(package, root) for root in roots) or not under(package, prefix):
    sys.exit(f"ish imported from {package}, not from the new environment's site-packages {sorted(map(str, roots))}")
native = package.parent / "native"
if native.exists() and any(p.is_file() for p in native.rglob("*")):
    sys.exit(f"the package installed from the sdist bundles a native library: {sorted(map(str, native.rglob('*')))}")
library = _kernel.load_native()
loaded = Path(library._name).resolve()
if loaded != expected_library:
    sys.exit(f"libish_core loaded from {loaded}, expected ISH_NATIVE_LIBRARY {expected_library}")
version = library.ish_ffi_abi_version()
if version >> 16 != ABI_MAJOR or (version & 0xFFFF) < ABI_MINOR:
    sys.exit(f"libish_core has ABI 0x{version:08X}, the SDK needs {ABI_MAJOR}.{ABI_MINOR}+")

async def run():
    agent = Agent(name="sdist_smoke", model_handler=lambda _request, _chunks: ModelResponse(content=answer))
    return (await agent.run_async("Reply with the smoke test phrase.")).content

content = asyncio.run(run())
if content != answer:
    sys.exit(f"unexpected agent answer {content!r}, expected {answer!r}")
print(f"ish {ish.__version__} from {package}")
print(f"libish_core {loaded} (ABI {version >> 16}.{version & 0xFFFF})")
"""


class Fail(Exception):
    pass


def run(command: list[str], timeout: float, **kwargs) -> subprocess.CompletedProcess:
    print("$ " + " ".join("<check script>" if "\n" in part else part for part in command), flush=True)
    try:
        done = subprocess.run(command, capture_output=True, text=True, timeout=timeout, check=False, **kwargs)
    except subprocess.TimeoutExpired as error:
        raise Fail(f"timed out after {timeout:.0f} s: {' '.join(command)}") from error
    if done.returncode != 0:
        raise Fail(f"exit {done.returncode}: {' '.join(command)}\nstdout:\n{done.stdout}\nstderr:\n{done.stderr}")
    return done


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("sdist", type=Path, help="the source distribution (.tar.gz)")
    parser.add_argument("library", type=Path, help="libish_core for this platform")
    parser.add_argument("--timeout", type=float, default=300.0)
    args = parser.parse_args(argv)
    sdist, library = args.sdist.resolve(), args.library.resolve()
    try:
        if not sdist.is_file() or not sdist.name.endswith(".tar.gz"):
            raise Fail(f"not a source distribution (.tar.gz): {sdist}")
        if not library.is_file():
            raise Fail(f"libish_core not found: {library}")
        with tempfile.TemporaryDirectory(prefix="ish-sdist-smoke-") as tmp:
            env_dir = Path(tmp) / "venv"
            venv.EnvBuilder(with_pip=True, clear=True).create(env_dir)
            python = env_dir / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
            env = {k: v for k, v in os.environ.items() if k not in ("PYTHONPATH", "PYTHONHOME", "ISH_NATIVE_LIBRARY", "VIRTUAL_ENV")}
            env["PIP_DISABLE_PIP_VERSION_CHECK"] = "1"
            # --no-binary: never a published wheel of the package in place of this sdist (pip builds it from the sdist).
            run([str(python), "-m", "pip", "install", "--no-cache-dir", "--no-binary", "ish-harness", str(sdist)], args.timeout,
                env=env)
            env["ISH_NATIVE_LIBRARY"] = str(library)
            # Run from the temporary folder with -I so neither the checkout nor PYTHONPATH can supply `ish`.
            done = run([str(python), "-I", "-c", CHECK, str(library), ANSWER], args.timeout, env=env, cwd=tmp)
            print(done.stdout, end="")
    except Fail as error:
        print(f"FAIL: {error}", file=sys.stderr)
        return 1
    print(f"Installed sdist smoke passed: {sdist.name} installed into a fresh environment, imported from its site-packages, "
          f"and ran an agent with ISH_NATIVE_LIBRARY={library}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
