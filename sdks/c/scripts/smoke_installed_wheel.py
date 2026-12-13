"""Prove the wheel installed by CI is imported from site-packages, loads its bundled libish_core and runs an agent."""

from __future__ import annotations

import asyncio
import os
import sys
import sysconfig
from pathlib import Path

from ish import Agent, AgentRequest, HostModelProvider, ModelResponse, _ish_core, _kernel
from ish._native import ABI_MAJOR, ABI_MINOR


def _under(path: Path, parent: Path) -> bool:
    try:
        path.relative_to(parent)
        return True
    except ValueError:
        return False


async def _run_agent() -> None:
    model = HostModelProvider(
        lambda _request: ModelResponse(content="installed wheel works")
    )
    agent = Agent(request=AgentRequest(agent_name="wheel_smoke", model_provider=model))
    result = await agent.run_async("Reply with the smoke test phrase.")
    if result.content != "installed wheel works":
        raise SystemExit(f"Unexpected Agent.run output: {result.content!r}")


def main() -> None:
    if os.environ.get("ISH_NATIVE_LIBRARY"):
        raise SystemExit("unset ISH_NATIVE_LIBRARY: the smoke test proves the wheel's bundled library")
    site_packages = Path(sysconfig.get_paths()["purelib"]).resolve()
    platlib = Path(sysconfig.get_paths()["platlib"]).resolve()
    package_path = Path(__import__("ish").__file__).resolve()
    layer_path = Path(_ish_core.__file__).resolve()
    library = _kernel.lib()
    library_path = Path(library._name).resolve()
    for name, path in (("ish", package_path), ("_ish_core", layer_path), ("libish_core", library_path)):
        if not (_under(path, site_packages) or _under(path, platlib)):
            raise SystemExit(f"{name} loaded from {path}, outside installed site-packages {site_packages}")
    if library_path.parent.name != "_native":
        raise SystemExit(f"libish_core is not the wheel's bundled library: {library_path}")
    version = library.ish_ffi_abi_version()
    # The ABI the SDK was generated against (sdks/c/abi/operations.json), not a literal.
    if version >> 16 != ABI_MAJOR or (version & 0xFFFF) < ABI_MINOR:
        raise SystemExit(f"bundled libish_core has ABI 0x{version:08X}, SDK needs {ABI_MAJOR}.{ABI_MINOR}+")

    asyncio.run(_run_agent())
    print(f"Installed wheel smoke passed on Python {sys.version.split()[0]}")
    print(f"ish package: {package_path}")
    print(f"Rust core library: {library_path} (ABI {version >> 16}.{version & 0xFFFF})")


if __name__ == "__main__":
    main()
