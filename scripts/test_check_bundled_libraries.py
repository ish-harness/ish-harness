"""Tests of scripts/check_bundled_libraries.py."""

from __future__ import annotations

import io
import importlib.util
import tarfile
import tempfile
import unittest
import zipfile
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

SCRIPT = Path(__file__).with_name("check_bundled_libraries.py")
spec = importlib.util.spec_from_file_location("check_bundled_libraries", SCRIPT)
assert spec and spec.loader
check = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check)


class CheckBundledLibraries(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.library = self.root / "libish_core.so"
        self.library.write_bytes(b"tested library")

    def tearDown(self) -> None:
        self.temp.cleanup()

    def wheel(self, files: dict[str, bytes]) -> Path:
        path = self.root / "ish_harness-0.0.0-py3-none-any.whl"
        with zipfile.ZipFile(path, "w") as package:
            for name, data in files.items():
                package.writestr(name, data)
        return path

    def tarball(self, files: dict[str, bytes]) -> Path:
        path = self.root / "ish-harness-0.0.0.tgz"
        with tarfile.open(path, "w:gz") as package:
            for name, data in files.items():
                info = tarfile.TarInfo(name)
                info.size = len(data)
                package.addfile(info, io.BytesIO(data))
        return path

    def run_main(self, *argv: str) -> int:
        with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
            return check.main(list(argv))

    def test_identical_library_in_a_wheel_passes(self) -> None:
        archive = self.wheel({"ish/__init__.py": b"", "ish/native/linux-x86_64/libish_core.so": b"tested library"})
        self.assertEqual(self.run_main(str(archive), f"native/linux-x86_64/libish_core.so={self.library}"), 0)

    def test_identical_library_in_an_npm_tarball_passes(self) -> None:
        archive = self.tarball({"package/native/linux-x86_64/libish_core.so": b"tested library"})
        self.assertEqual(self.run_main(str(archive), f"native/linux-x86_64/libish_core.so={self.library}"), 0)

    def test_a_changed_library_fails(self) -> None:
        archive = self.wheel({"ish/native/linux-x86_64/libish_core.so": b"patched library"})
        self.assertEqual(self.run_main(str(archive), f"native/linux-x86_64/libish_core.so={self.library}"), 1)

    def test_a_missing_library_fails(self) -> None:
        archive = self.wheel({"ish/__init__.py": b""})
        self.assertEqual(self.run_main(str(archive), f"native/linux-x86_64/libish_core.so={self.library}"), 1)

    def test_an_untested_extra_library_fails(self) -> None:
        archive = self.wheel(
            {
                "ish/native/linux-x86_64/libish_core.so": b"tested library",
                "ish_harness.libs/libssl.so.3": b"grafted",
            }
        )
        self.assertEqual(self.run_main(str(archive), f"native/linux-x86_64/libish_core.so={self.library}"), 1)

    def test_a_malformed_argument_is_a_usage_error(self) -> None:
        archive = self.wheel({"ish/native/linux-x86_64/libish_core.so": b"tested library"})
        self.assertEqual(self.run_main(str(archive), "native/linux-x86_64/libish_core.so"), 2)


if __name__ == "__main__":
    unittest.main()
