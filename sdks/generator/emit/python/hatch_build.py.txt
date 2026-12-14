"""Wheel build hook: a wheel that bundles the prebuilt libish_core (src/ish/_native/) is a platform wheel.

The library is reached through ctypes, so the wheel is not tied to a Python version or ABI: it is tagged
``py3-none-<platform>``. ``ISH_WHEEL_PLATFORM`` overrides the platform tag (CI sets e.g. ``manylinux_2_28_x86_64``).
"""

import os
import sysconfig
from pathlib import Path

from hatchling.builders.hooks.plugin.interface import BuildHookInterface

LIBRARIES = ("libish_core.dylib", "libish_core.so", "ish_core.dll")


def platform_tag() -> str:
    return os.environ.get("ISH_WHEEL_PLATFORM") or sysconfig.get_platform().replace("-", "_").replace(".", "_")


class NativeLibraryHook(BuildHookInterface):
    def initialize(self, version, build_data):
        native = Path(self.root) / "src" / "ish" / "_native"
        if any((native / name).is_file() for name in LIBRARIES):
            build_data["pure_python"] = False
            build_data["tag"] = f"py3-none-{platform_tag()}"
