#!/usr/bin/env python3
"""Tests of the portability checks of scripts/build_native_library.py (run: python3 -m unittest -v scripts/test_build_native_library.py)."""

from __future__ import annotations

import contextlib
import io
import struct
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import build_native_library as native  # noqa: E402

DYNAMIC = """
Dynamic section at offset 0x5f1c28 contains 30 entries:
  Tag        Type                         Name/Value
 0x0000000000000001 (NEEDED)             Shared library: [libgcc_s.so.1]
 0x0000000000000001 (NEEDED)             Shared library: [libm.so.6]
 0x0000000000000001 (NEEDED)             Shared library: [libc.so.6]
 0x000000000000000e (SONAME)             Library soname: [libish_core.so]
"""

VERSIONS = """
Version needs section '.gnu.version_r' contains 3 entries:
 Addr: 0x0000000000016dd8  Offset: 0x016dd8  Link: 4 (.dynstr)
  000000: Version: 1  File: libgcc_s.so.1  Cnt: 2
  0x0010:   Name: GCC_4.2.0  Flags: none  Version: 9
  0x0020:   Name: GCC_3.0  Flags: none  Version: 3
  0x0030: Version: 1  File: libc.so.6  Cnt: 4
  0x0040:   Name: GLIBC_2.28  Flags: none  Version: 12
  0x0050:   Name: GLIBC_2.3.4  Flags: none  Version: 8
  0x0060:   Name: GLIBC_2.2.5  Flags: none  Version: 2
  0x0070:   Name: GLIBC_2.17  Flags: none  Version: 5
"""


def pe(imports: list[str], delayed: list[str] = ()) -> bytes:
    """A minimal PE32+ file: one section holding the import and delay-import descriptors and the DLL names."""
    section_rva, raw = 0x1000, 0x200
    body = bytearray(0x400)
    names_at = 0x100
    name_rvas = []
    for name in [*imports, *delayed]:
        name_rvas.append(section_rva + names_at)
        body[names_at:names_at + len(name) + 1] = name.encode() + b"\0"
        names_at += len(name) + 1
    for index, rva in enumerate(name_rvas[:len(imports)]):
        struct.pack_into("<IIIII", body, 20 * index, 0, 0, 0, rva, 0)
    delay_at = 0x80
    for index, rva in enumerate(name_rvas[len(imports):]):
        struct.pack_into("<IIIIIIII", body, delay_at + 32 * index, 1, rva, 0, 0, 0, 0, 0, 0)
    head = bytearray(raw)
    head[0:2] = b"MZ"
    struct.pack_into("<I", head, 0x3C, 0x40)
    head[0x40:0x44] = b"PE\0\0"
    optional_size = 112 + 16 * 8
    struct.pack_into("<HHIIIHH", head, 0x44, 0x8664, 1, 0, 0, 0, optional_size, 0x2022)
    optional = 0x58
    struct.pack_into("<H", head, optional, 0x20B)
    directories = optional + 112
    struct.pack_into("<II", head, directories + 8 * 1, section_rva, 20 * (len(imports) + 1))
    if delayed:
        struct.pack_into("<II", head, directories + 8 * 13, section_rva + delay_at, 32 * (len(delayed) + 1))
    table = optional + optional_size
    head[table:table + 8] = b".idata\0\0"
    struct.pack_into("<IIII", head, table + 8, len(body), section_rva, len(body), raw)
    return bytes(head) + bytes(body)


class ElfChecks(unittest.TestCase):
    def test_a_library_of_the_baseline_passes(self):
        self.assertEqual(native.elf_problems(DYNAMIC, VERSIONS), [])
        self.assertEqual(native.glibc_versions(VERSIONS)[-1], (2, 28))

    def test_a_system_tls_library_fails(self):
        dynamic = DYNAMIC + " 0x0000000000000001 (NEEDED)             Shared library: [libssl.so.3]\n" \
                            " 0x0000000000000001 (NEEDED)             Shared library: [libcrypto.so.3]\n"
        problems = native.elf_problems(dynamic, VERSIONS)
        self.assertEqual(len(problems), 2)
        self.assertIn("libssl.so.3", problems[0])

    def test_a_glibc_symbol_newer_than_the_baseline_fails(self):
        problems = native.elf_problems(DYNAMIC, VERSIONS + "  0x0080:   Name: GLIBC_2.34  Flags: none  Version: 13\n")
        self.assertEqual(problems, ["needs GLIBC_2.34, newer than the GLIBC_2.28 baseline"])
        # 2.3.4 is older than 2.28: versions compare as numbers, not text.
        self.assertLess(max(native.glibc_versions(VERSIONS.replace("GLIBC_2.28", "GLIBC_2.3.4"))), (2, 28))

    def test_output_that_lists_no_glibc_version_fails(self):
        self.assertTrue(native.elf_problems(DYNAMIC, ""))


class PeChecks(unittest.TestCase):
    def test_imports_and_delay_imports_are_read(self):
        data = pe(["KERNEL32.dll", "bcrypt.dll"], ["secur32.dll"])
        self.assertEqual(native.pe_imports(data), ["KERNEL32.dll", "bcrypt.dll", "secur32.dll"])

    def test_a_statically_linked_runtime_passes(self):
        self.assertEqual(native.pe_problems(native.pe_imports(pe(["KERNEL32.dll", "ntdll.dll", "WS2_32.dll"]))), [])

    def test_the_vc_runtime_or_the_ucrt_fails(self):
        imports = native.pe_imports(pe(["KERNEL32.dll", "VCRUNTIME140.dll", "api-ms-win-crt-runtime-l1-1-0.dll"]))
        problems = native.pe_problems(imports)
        self.assertEqual(len(problems), 2)
        self.assertIn("VCRUNTIME140.dll", problems[0])

    def test_an_unreadable_import_table_fails(self):
        self.assertTrue(native.pe_problems([]))
        with self.assertRaises(ValueError):
            native.pe_imports(b"\x7fELF")


class MachOChecks(unittest.TestCase):
    def test_system_libraries_pass_and_others_fail(self):
        otool = ("target/release/libish_core.dylib:\n"
                 "\t/Users/runner/work/target/release/deps/libish_core.dylib (compatibility version 0.0.0, current version 0.0.0)\n"
                 "\t/System/Library/Frameworks/Security.framework/Versions/A/Security (compatibility version 1.0.0)\n"
                 "\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0, current version 1351.0.0)\n")
        self.assertEqual(native.macho_problems(otool), [])
        problems = native.macho_problems(otool + "\t/opt/homebrew/opt/openssl@3/lib/libssl.3.dylib (compatibility version 3.0.0)\n")
        self.assertEqual(len(problems), 1)


LOAD_COMMANDS = """target/release/libish_core.dylib:
Load command 0
      cmd LC_SEGMENT_64
  cmdsize 1032
  segname __TEXT
Load command 9
      cmd LC_BUILD_VERSION
  cmdsize 32
 platform 1
    minos {minos}
      sdk 15.2
   ntools 1
     tool 3
  version 1115.7.3
Load command 10
      cmd LC_SOURCE_VERSION
  cmdsize 16
  version 0.0
"""

VERSION_MIN = """libold.dylib:
Load command 8
      cmd LC_VERSION_MIN_MACOSX
  cmdsize 16
  version {version}
      sdk 10.14
"""


class LinuxBuildImage(unittest.TestCase):
    def test_every_build_image_is_pinned_by_digest(self) -> None:
        self.assertEqual(set(native.MANYLINUX_IMAGES), {"x86_64", "aarch64"})
        for arch, image in native.MANYLINUX_IMAGES.items():
            self.assertRegex(image, rf"^quay\.io/pypa/manylinux_2_28_{arch}@sha256:[0-9a-f]{{64}}$")


class MachOMinimumVersion(unittest.TestCase):
    def test_the_claimed_minimum_passes(self):
        output = LOAD_COMMANDS.format(minos="11.0")
        self.assertEqual(native.macho_minimum_versions(output), [(11, 0)])
        self.assertEqual(native.macho_version_problems(output), [])

    def test_an_older_minimum_passes(self):
        self.assertEqual(native.macho_version_problems(VERSION_MIN.format(version="10.12")), [])
        self.assertEqual(native.macho_minimum_versions(VERSION_MIN.format(version="10.12")), [(10, 12)])

    def test_a_newer_minimum_fails(self):
        for minos in ("14.0", "11.0.1", "11.1"):
            problems = native.macho_version_problems(LOAD_COMMANDS.format(minos=minos))
            self.assertEqual(len(problems), 1, minos)
            self.assertIn(minos, problems[0])
            self.assertIn(native.macos_minimum(), problems[0])
        self.assertTrue(native.macho_version_problems(VERSION_MIN.format(version="12.3")))

    def test_the_source_version_is_not_taken_for_the_minimum(self):
        # LC_SOURCE_VERSION and the tool entry also carry a `version` line.
        self.assertEqual(native.macho_minimum_versions(LOAD_COMMANDS.format(minos="11.0")), [(11, 0)])

    def test_a_missing_or_unreadable_minimum_fails(self):
        self.assertTrue(native.macho_version_problems(""))
        self.assertTrue(native.macho_version_problems(LOAD_COMMANDS.format(minos="eleven")))
        no_macos = LOAD_COMMANDS.format(minos="11.0").replace(" platform 1", " platform 2")  # iOS
        self.assertTrue(native.macho_version_problems(no_macos))

    def test_the_build_sets_the_deployment_target_to_the_claimed_minimum(self):
        self.assertEqual(native.macos_minimum(), "11.0")
        source = Path(native.__file__).read_text()
        self.assertIn('env["MACOSX_DEPLOYMENT_TARGET"] = macos_minimum()', source)

    def test_the_macos_wheel_tag_names_the_same_minimum(self):
        sys.path.insert(0, str(Path(native.ROOT)))
        import build_wheel

        major, minor = native.MACOS_MINIMUM
        self.assertTrue(build_wheel.macos_wheel_platform().startswith(f"macosx_{major}_{minor}_"))
        self.assertNotIn("universal2", build_wheel.macos_wheel_platform())


class TestHooks(unittest.TestCase):
    def test_a_library_that_holds_a_test_hook_is_refused(self):
        for name in (b"ISH_ABI_MUTATE", b"ISH_ABI_FAULT_INJECT", b"ISH_SUPERVISOR_TEST_REPLY_DELAY_MS", b"ISH_SUPERVISOR_NO_CGROUP", b"ISH_SUPERVISOR_TEST_ACL_FAILS"):
            problems = native.test_hook_problems(b"\x00code" + name + b"\x00")
            self.assertEqual(len(problems), 1, name)
        self.assertEqual(native.test_hook_problems(b"ISH_ABI_TRACE_FILE ISH_SUPERVISOR_STDERR"), [])

    def test_check_reads_the_whole_library_for_them(self):
        with tempfile.TemporaryDirectory() as folder, \
                mock.patch.object(native, "pe_imports", return_value=["KERNEL32.dll"]), \
                contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            library = Path(folder) / "ish_core.dll"
            library.write_bytes(b"MZ" + b"\x00" * 64)
            self.assertEqual(native.check(library), 0)
            library.write_bytes(b"MZ" + b"\x00" * 64 + b"ISH_ABI_MUTATE")
            self.assertEqual(native.check(library), 1)


class Features(unittest.TestCase):
    def test_the_linux_build_uses_rustls_with_the_system_roots_and_no_native_tls(self):
        self.assertIn("rustls-tls-native-roots", native.FEATURES["linux"].split(","))
        self.assertNotIn("native-tls", native.FEATURES["linux"].split(","))
        self.assertEqual(native.main(["features", "linux"]), 0)


if __name__ == "__main__":
    unittest.main()
