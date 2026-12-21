import os
import pathlib
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile
import unittest

HERE = pathlib.Path(__file__).resolve().parent
PACKAGE = HERE / "package_ish_release.py"
INSTALL = HERE / "install_ish.sh"


def fake_elf(path, machine):
    header = bytearray(64)
    header[:4] = b"\x7fELF"
    header[4] = 2
    header[5] = 1
    header[18:20] = struct.pack("<H", machine)
    pathlib.Path(path).write_bytes(bytes(header) + b"#!/bin/sh\necho ish 0.2.1\n")
    os.chmod(path, 0o755)


def run(*args, **kwargs):
    return subprocess.run([sys.executable, str(PACKAGE), *args], capture_output=True, text=True, **kwargs)


@unittest.skipUnless(shutil.which("readelf"), "readelf (binutils) is needed to check a binary is static")
class PackageTest(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.root = pathlib.Path(self.dir.name)

    def test_packages_checks_and_is_reproducible(self):
        binary = self.root / "ish"
        fake_elf(binary, 62)
        for out in ("a", "b"):
            done = run("package", "--binary", str(binary), "--target", "x86_64-unknown-linux-musl", "--version", "0.2.1", "--out", str(self.root / out))
            self.assertEqual(done.returncode, 0, done.stderr)
        tarball = self.root / "a/ish-0.2.1-x86_64-unknown-linux-musl.tar.gz"
        self.assertEqual(tarball.read_bytes(), (self.root / "b" / tarball.name).read_bytes())
        with tarfile.open(tarball) as archive:
            self.assertEqual(sorted(archive.getnames()), ["LICENSE", "ish"])
        checked = run("check", str(tarball))
        self.assertEqual(checked.returncode, 0, checked.stderr)

    def test_refuses_the_wrong_architecture_and_a_bad_version(self):
        binary = self.root / "ish"
        fake_elf(binary, 183)
        wrong = run("package", "--binary", str(binary), "--target", "x86_64-unknown-linux-musl", "--version", "0.2.1", "--out", str(self.root / "o"))
        self.assertNotEqual(wrong.returncode, 0)
        fake_elf(binary, 62)
        pre = run("package", "--binary", str(binary), "--target", "x86_64-unknown-linux-musl", "--version", "0.2.1-rc1", "--out", str(self.root / "o"))
        self.assertNotEqual(pre.returncode, 0)

    def test_check_detects_a_changed_tarball(self):
        binary = self.root / "ish"
        fake_elf(binary, 62)
        run("package", "--binary", str(binary), "--target", "x86_64-unknown-linux-musl", "--version", "0.2.1", "--out", str(self.root / "o"))
        tarball = self.root / "o/ish-0.2.1-x86_64-unknown-linux-musl.tar.gz"
        tarball.write_bytes(tarball.read_bytes() + b"x")
        self.assertEqual(run("check", str(tarball)).returncode, 1)

    @unittest.skipUnless(sys.platform.startswith("linux") and shutil.which("curl"), "the installer targets Linux")
    def test_installer_downloads_checks_and_unpacks(self):
        arch = subprocess.run(["uname", "-m"], capture_output=True, text=True).stdout.strip()
        arch = "aarch64" if arch in ("aarch64", "arm64") else "x86_64"
        binary = self.root / "ish"
        fake_elf(binary, 62 if arch == "x86_64" else 183)
        release = self.root / "rel/v0.2.1"
        run("package", "--binary", str(binary), "--target", f"{arch}-unknown-linux-musl", "--version", "0.2.1", "--out", str(release))
        env = dict(os.environ, ISH_VERSION="0.2.1", ISH_INSTALL_DIR=str(self.root / "bin"), ISH_RELEASE_BASE=f"file://{self.root / 'rel'}")
        done = subprocess.run(["sh", str(INSTALL)], env=env, capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertTrue((self.root / "bin/ish").exists())
        (release / f"ish-0.2.1-{arch}-unknown-linux-musl.tar.gz.sha256").write_text("0" * 64 + "  x\n")
        bad = subprocess.run(["sh", str(INSTALL)], env=env, capture_output=True, text=True)
        self.assertNotEqual(bad.returncode, 0)


if __name__ == "__main__":
    unittest.main()
