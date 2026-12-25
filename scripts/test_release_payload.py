"""A signed binary of a published release must be the approved unsigned binary once its signature is taken off."""

import pathlib
import struct
import subprocess
import sys
import tempfile
import unittest

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import package_ish_release as packager  # noqa: E402
import sign_ish_release as signer  # noqa: E402
from test_package_ish_release import VERSION, fake_pe  # noqa: E402

MAC, WINDOWS = "aarch64-apple-darwin", "x86_64-pc-windows-msvc"


def fake_macho(path, code=b"the code", signature=b"ad-hoc"):
    """A Mach-O with its code, __LINKEDIT and a signature that ends the file, as codesign leaves it."""
    name = b"/usr/lib/libSystem.B.dylib".ljust(32, b"\0")
    commands = [struct.pack("<IIIIII", 0x32, 24, 1, 11 << 16, 0, 0),
                struct.pack("<IIIIII", 0xC, 24 + len(name), 24, 0, 0, 0) + name]
    linkedit = 32 + sum(map(len, commands)) + 72 + 16 + len(code)
    commands.append(struct.pack("<II16sQQQQIIII", 0x19, 72, b"__LINKEDIT", 0, len(signature) + 4096, linkedit,
                                16 + len(signature), 1, 1, 0, 0))
    commands.append(struct.pack("<IIII", 0x1D, 16, linkedit + 16, len(signature)))
    header = struct.pack("<IIIIIIII", 0xFEEDFACF, 0x0100000C, 0, 2, len(commands), sum(map(len, commands)), 0, 0)
    pathlib.Path(path).write_bytes(header + b"".join(commands) + code + bytes(16) + signature)


def signed_pe(path, certificate=b"certificate"):
    """fake_pe with an Authenticode signature, as signtool appends it."""
    fake_pe(path)
    data = bytearray(pathlib.Path(path).read_bytes())
    data += bytes(-len(data) % 8)
    optional = 0x98
    struct.pack_into("<II", data, optional + 112 + 32, len(data), len(certificate))
    struct.pack_into("<I", data, optional + 64, 12345)  # the checksum signing sets
    pathlib.Path(path).write_bytes(bytes(data) + certificate)


class Archives(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = pathlib.Path(self.temp.name)

    def archive(self, folder, target, make):
        binary = self.root / "program"
        make(binary)
        out = self.root / folder
        done = subprocess.run([sys.executable, str(HERE / "package_ish_release.py"), "package", "--binary", str(binary),
                               "--target", target, "--version", VERSION, "--out", str(out)], capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stderr)
        return out / f"ish-{VERSION}-{target}{packager.suffix_of(target)}"


class PayloadTest(Archives):
    def test_another_signature_over_the_approved_binary_passes(self):
        for target, unsigned, signed in [
                (MAC, fake_macho, lambda path: fake_macho(path, signature=b"a Developer ID signature, far longer" * 40)),
                (WINDOWS, fake_pe, signed_pe)]:
            with self.subTest(target):
                approved = self.archive("approved", target, unsigned)
                published = self.archive("published", target, signed)
                self.assertNotEqual(approved.read_bytes(), published.read_bytes())
                self.assertEqual(signer.same_release(published, approved), [])

    def test_a_signed_binary_of_other_code_is_refused(self):
        def other_pe(path):
            signed_pe(path)
            data = bytearray(pathlib.Path(path).read_bytes())
            data[0x300] ^= 1
            pathlib.Path(path).write_bytes(data)

        for target, unsigned, signed in [(MAC, fake_macho, lambda path: fake_macho(path, code=b"other code")),
                                         (WINDOWS, fake_pe, other_pe)]:
            with self.subTest(target):
                approved = self.archive("approved", target, unsigned)
                problems = signer.same_release(self.archive("published", target, signed), approved)
                self.assertIn("not the approved binary", problems[0])

    def test_bytes_hidden_after_a_signature_are_refused(self):
        for target, unsigned, signed in [(MAC, fake_macho, fake_macho), (WINDOWS, fake_pe, signed_pe)]:
            def appended(path, signed=signed):
                signed(path)
                pathlib.Path(path).write_bytes(pathlib.Path(path).read_bytes() + b"more")

            with self.subTest(target):
                approved = self.archive("approved", target, unsigned)
                problems = signer.same_release(self.archive("published", target, appended), approved)
                self.assertIn("does not end the file", problems[0])


if __name__ == "__main__":
    unittest.main()
