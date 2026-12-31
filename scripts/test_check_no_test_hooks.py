"""Tests of scripts/check_no_test_hooks.py."""

from __future__ import annotations

import io
import sys
import tarfile
import tempfile
import unittest
import zipfile
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_no_test_hooks as check  # noqa: E402

CLEAN = b"\x7fELF" + b"\x00" * 32 + b"ISH_ABI_TRACE_FILE"
HOOKED = b"\x7fELF" + b"\x00" * 32 + b"ISH_ABI_FAULT_INJECT"


def zipped(files: dict[str, bytes]) -> bytes:
    out = io.BytesIO()
    with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as package:
        for name, data in files.items():
            package.writestr(name, data)
    return out.getvalue()


def tarred(files: dict[str, bytes]) -> bytes:
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode="w:gz") as package:
        for name, data in files.items():
            info = tarfile.TarInfo(name)
            info.size = len(data)
            package.addfile(info, io.BytesIO(data))
    return out.getvalue()


class CheckNoTestHooks(unittest.TestCase):
    def setUp(self) -> None:
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)

    def run_on(self, name: str, data: bytes) -> int:
        path = self.root / name
        path.write_bytes(data)
        return self.run_main(str(path))

    def run_main(self, *argv: str) -> int:
        with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
            return check.main(list(argv))

    def test_a_hooked_library_is_refused_in_every_kind_of_package(self) -> None:
        for library, status in ((CLEAN, 0), (HOOKED, 1)):
            packages = {
                "ish.whl": zipped({"ish/native/linux-x86_64/libish_core.so": library}),
                "ish.jar": zipped({"native/linux-x86_64/libish_core.so": library}),
                "ish.nupkg": zipped({"contentFiles/any/net10.0/native/linux-x86_64/libish_core.so": library}),
                "ish.tgz": tarred({"package/native/linux-x86_64/libish_core.so": library}),
                "ish.tar.gz": tarred({"ish-0.0.0/ish": library}),
                "libish_core.so": library,
                "outer.zip": zipped({"inner.jar": zipped({"libish_core.so": library})}),
            }
            for name, data in packages.items():
                with self.subTest(name=name, status=status):
                    self.assertEqual(self.run_on(name, data), status)

    def test_every_library_format_is_recognised_whatever_its_name(self) -> None:
        for magic in (b"MZ", b"\xcf\xfa\xed\xfe", b"\xca\xfe\xba\xbe\x00\x00\x00\x02", b"!<arch>\n"):
            with self.subTest(magic=magic):
                self.assertEqual(self.run_on("data.bin", magic + b"\x00ISH_ABI_FAULT_INJECT\x00"), 1)

    def test_one_hooked_library_among_clean_ones_in_a_folder_is_refused(self) -> None:
        (self.root / "go-native").mkdir()
        (self.root / "go-native" / "a.so").write_bytes(CLEAN)
        self.assertEqual(self.run_main(str(self.root)), 0)
        (self.root / "go-native" / "b.so").write_bytes(HOOKED)
        self.assertEqual(self.run_main(str(self.root)), 1)

    def test_a_source_file_or_java_class_may_name_a_hook(self) -> None:
        java = b"\xca\xfe\xba\xbe\x00\x00\x00\x45ISH_ABI_FAULT_INJECT"
        self.assertEqual(self.run_on("ish.jar", zipped({"libish_core.so": CLEAN, "Glue.java": b"ISH_ABI_FAULT_INJECT", "Glue.class": java})), 0)

    def test_a_check_that_would_prove_nothing_fails(self) -> None:
        self.assertEqual(self.run_on("ish.whl", zipped({"ish/__init__.py": b""})), 2)
        self.assertEqual(self.run_main(str(self.root / "missing.whl")), 2)
        self.assertEqual(self.run_main(), 2)


if __name__ == "__main__":
    unittest.main()
