"""The wheel is a platform wheel only when it holds a native library; the one built from the sdist holds none."""

import pathlib
import sys
import tempfile
import types
import unittest
import zipfile
from unittest import mock

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import check_sdist_wheel  # noqa: E402

HOOK = HERE.parent / "sdks/python/hatch_build.py"  # generated: run sdks/generator/generate.py first


def build_data(root: pathlib.Path) -> dict:
    """What the generated build hook sets for a source tree at `root` (hatchling and packaging stood in)."""
    interface = types.ModuleType("interface")
    interface.BuildHookInterface = object
    tags = types.ModuleType("packaging.tags")
    tags.platform_tags = lambda: iter(["macosx_11_0_arm64"])
    modules = {"hatchling.builders.hooks.plugin.interface": interface, "packaging.tags": tags}
    with mock.patch.dict(sys.modules, modules), mock.patch.dict("os.environ", {"ISH_WHEEL_PLATFORM": ""}):
        namespace: dict = {}
        exec(compile(HOOK.read_text(encoding="utf-8"), str(HOOK), "exec"), namespace)
        hook = namespace["NativeLibraryHook"]()
        hook.root = str(root)
        data: dict = {}
        hook.initialize("standard", data)
    return data


class WheelTagTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = pathlib.Path(temp.name)

    def test_without_a_library_the_wheel_stays_pure(self):
        (self.root / "src/ish/native/linux-x86_64").mkdir(parents=True)
        self.assertEqual(build_data(self.root), {})

    def test_with_a_library_it_is_a_platform_wheel(self):
        folder = self.root / "src/ish/native/linux-x86_64"
        folder.mkdir(parents=True)
        (folder / "libish_core.so").write_bytes(b"x")
        self.assertEqual(build_data(self.root), {"pure_python": False, "tag": "py3-none-macosx_11_0_arm64"})

    def test_the_wheel_check_refuses_a_platform_tag(self):
        for tag, pure, problems in [("py3-none-any", "true", 0), ("py3-none-manylinux_2_28_x86_64", "false", 2)]:
            wheel = self.root / f"ish_harness-0.2.1-{tag}.whl"
            with zipfile.ZipFile(wheel, "w") as archive:
                archive.writestr("ish/__init__.py", "")
                archive.writestr("ish_harness-0.2.1.dist-info/WHEEL", f"Root-Is-Purelib: {pure}\n")
            self.assertEqual(len(check_sdist_wheel.problems(wheel)), problems, tag)


if __name__ == "__main__":
    unittest.main()
