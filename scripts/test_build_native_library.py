#!/usr/bin/env python3
"""Tests of the portability checks of scripts/build_native_library.py (run: python3 -m unittest -v scripts/test_build_native_library.py)."""

from __future__ import annotations

import struct
import sys
import unittest
from pathlib import Path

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


class Features(unittest.TestCase):
    def test_the_linux_build_uses_rustls_with_the_system_roots_and_no_native_tls(self):
        self.assertIn("rustls-tls-native-roots", native.FEATURES["linux"].split(","))
        self.assertNotIn("native-tls", native.FEATURES["linux"].split(","))
        self.assertEqual(native.main(["features", "linux"]), 0)


if __name__ == "__main__":
    unittest.main()
