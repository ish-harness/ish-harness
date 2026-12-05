"""Prove the native wheel installed by CI is imported and can run an agent."""

from __future__ import annotations

import asyncio
import importlib.machinery
import sys
import sysconfig
from pathlib import Path

from ish import Agent, HostModelProvider, ModelResponse, _ish_core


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
    agent = Agent(model=model, tools=[])
    result = await agent.run("Reply with the smoke test phrase.")
    if result.content != "installed wheel works":
        raise SystemExit(f"Unexpected Agent.run output: {result.content!r}")


def main() -> None:
    site_packages = Path(sysconfig.get_paths()["purelib"]).resolve()
    package_path = Path(__import__("ish").__file__).resolve()
    extension_path = Path(_ish_core.__file__).resolve()
    if not _under(package_path, site_packages):
        raise SystemExit(
            f"ish imported from {package_path}, outside installed site-packages {site_packages}"
        )
    if not _under(extension_path, site_packages):
        raise SystemExit(
            f"_ish_core imported from {extension_path}, outside installed site-packages {site_packages}"
        )
    if not any(str(extension_path).endswith(suffix) for suffix in importlib.machinery.EXTENSION_SUFFIXES):
        raise SystemExit(f"_ish_core is not a native Python extension: {extension_path}")

    asyncio.run(_run_agent())
    print(f"Installed wheel smoke passed on Python {sys.version.split()[0]}")
    print(f"ish package: {package_path}")
    print(f"Rust extension: {extension_path}")


if __name__ == "__main__":
    main()
