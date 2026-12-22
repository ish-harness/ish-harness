import hashlib
import io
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
TOP = "ish-0.2.1-x86_64-unknown-linux-musl"
LAYOUT = [TOP, f"{TOP}/LICENSE", f"{TOP}/ish", f"{TOP}/ish-logo.svg"]


def fake_elf(path, machine, text="ish 0.2.1"):
    """A minimal static ELF for `machine` (62 x86_64, 183 aarch64) that prints `text` and a newline, then exits 0."""
    msg = (text + "\n").encode()
    if machine == 62:
        # mov eax,1; mov edi,1; lea rsi,[rip+16]; mov edx,len; syscall; mov eax,60; xor edi,edi; syscall
        code = (b"\xb8\x01\x00\x00\x00\xbf\x01\x00\x00\x00\x48\x8d\x35" + struct.pack("<i", 16)
                + b"\xba" + struct.pack("<I", len(msg)) + b"\x0f\x05\xb8\x3c\x00\x00\x00\x31\xff\x0f\x05")
    else:
        # mov x0,#1; adr x1,msg; mov x2,#len; mov x8,#64; svc #0; mov x0,#0; mov x8,#93; svc #0
        words = [0xD2800020, 0x100000E1, 0xD2800002 | (len(msg) << 5), 0xD2800808, 0xD4000001, 0xD2800000,
                 0xD2800BA8, 0xD4000001]
        code = struct.pack("<8I", *words)
    base, headers = 0x400000, 64 + 56
    size = headers + len(code) + len(msg)
    ident = b"\x7fELF\x02\x01\x01" + bytes(9)
    elf = ident + struct.pack("<HHIQQQIHHHHHH", 2, machine, 1, base + headers, 64, 0, 0, 64, 56, 1, 0, 0, 0)
    elf += struct.pack("<IIQQQQQQ", 1, 5, 0, base, base, size, size, 0x1000)
    pathlib.Path(path).write_bytes(elf + code + msg)
    os.chmod(path, 0o755)


def host_arch():
    arch = subprocess.run(["uname", "-m"], capture_output=True, text=True).stdout.strip()
    return "aarch64" if arch in ("aarch64", "arm64") else "x86_64"


class Base(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.root = pathlib.Path(self.dir.name)
        # A stand-in readelf: the fake binaries are not real ELF files, so the static check reads what this prints.
        self.tools = self.root / "tools"
        self.tools.mkdir()
        self.readelf("")

    def readelf(self, output):
        stub = self.tools / "readelf"
        stub.write_text(f"#!/bin/sh\nprintf '%s' '{output}'\n")
        stub.chmod(0o755)

    def run_packager(self, *args):
        env = dict(os.environ, PATH=f"{self.tools}{os.pathsep}{os.environ.get('PATH', '')}")
        return subprocess.run([sys.executable, str(PACKAGE), *args], capture_output=True, text=True, env=env)

    def package(self, out, arch="x86_64", version="0.2.1"):
        binary = self.root / "ish"
        fake_elf(binary, 62 if arch == "x86_64" else 183)
        return self.run_packager("package", "--binary", str(binary), "--target", f"{arch}-unknown-linux-musl",
                                 "--version", version, "--out", str(out))


class PackageTest(Base):
    def test_packages_checks_and_is_reproducible(self):
        for out in ("a", "b"):
            done = self.package(self.root / out)
            self.assertEqual(done.returncode, 0, done.stderr)
        tarball = self.root / f"a/{TOP}.tar.gz"
        self.assertEqual(tarball.read_bytes(), (self.root / "b" / tarball.name).read_bytes())
        self.assertEqual(sorted(p.name for p in (self.root / "a").iterdir()), [tarball.name, f"{tarball.name}.sha256"])
        digest = hashlib.sha256(tarball.read_bytes()).hexdigest()
        self.assertEqual((self.root / f"a/{tarball.name}.sha256").read_text(), f"{digest}  {tarball.name}\n")
        with tarfile.open(tarball) as archive:
            members = archive.getmembers()
            self.assertEqual([m.name for m in members], LAYOUT)
            self.assertEqual({(m.uid, m.gid, m.uname, m.gname, m.mtime) for m in members}, {(0, 0, "", "", 0)})
            modes = {m.name: m.mode for m in members}
            self.assertEqual(modes, {TOP: 0o755, f"{TOP}/LICENSE": 0o644, f"{TOP}/ish": 0o755, f"{TOP}/ish-logo.svg": 0o644})
            self.assertTrue(archive.getmember(TOP).isdir())
            self.assertEqual(archive.extractfile(f"{TOP}/ish-logo.svg").read(), (HERE.parent / "docs/assets/ish-logo.svg").read_bytes())
        checked = self.run_packager("check", str(tarball))
        self.assertEqual(checked.returncode, 0, checked.stderr)

    def test_refuses_the_wrong_architecture_a_bad_version_and_a_dynamic_binary(self):
        binary = self.root / "ish"
        fake_elf(binary, 183)
        wrong = self.run_packager("package", "--binary", str(binary), "--target", "x86_64-unknown-linux-musl",
                                  "--version", "0.2.1", "--out", str(self.root / "o"))
        self.assertNotEqual(wrong.returncode, 0)
        self.assertNotEqual(self.package(self.root / "o", version="0.2.1-rc1").returncode, 0)
        self.readelf(" 0x0000000000000001 (NEEDED)             Shared library: [libc.so.6]\n")
        dynamic = self.package(self.root / "o")
        self.assertNotEqual(dynamic.returncode, 0)
        self.assertIn("dynamically linked", dynamic.stderr)

    def test_check_detects_a_changed_tarball(self):
        self.package(self.root / "o")
        tarball = self.root / f"o/{TOP}.tar.gz"
        tarball.write_bytes(tarball.read_bytes() + b"x")
        self.assertEqual(self.run_packager("check", str(tarball)).returncode, 1)

    def test_check_refuses_another_layout(self):
        out = self.root / "o"
        out.mkdir()
        binary = self.root / "ish"
        fake_elf(binary, 62)
        for label, members in {
            "members at the root": [("ish", binary), ("LICENSE", HERE.parent / "LICENSE")],
            "an extra member": [(TOP, None), (f"{TOP}/ish", binary), (f"{TOP}/LICENSE", HERE.parent / "LICENSE"),
                                (f"{TOP}/ish-logo.svg", HERE.parent / "LICENSE"), (f"{TOP}/extra", binary)],
            "ish a symlink": [(TOP, None), (f"{TOP}/ish", "symlink"), (f"{TOP}/LICENSE", HERE.parent / "LICENSE"),
                              (f"{TOP}/ish-logo.svg", HERE.parent / "LICENSE")],
        }.items():
            with self.subTest(label):
                tarball = write_tarball(out, f"{TOP}.tar.gz", members)
                done = self.run_packager("check", str(tarball))
                self.assertEqual(done.returncode, 1, done.stdout)


def write_tarball(out, name, members):
    """A tarball of `members` ((name, source path | None for a folder | "symlink")) and its .sha256 file."""
    raw = io.BytesIO()
    with tarfile.open(fileobj=raw, mode="w:gz") as archive:
        for member, source in members:
            info = tarfile.TarInfo(member)
            if source is None:
                info.type, info.mode = tarfile.DIRTYPE, 0o755
                archive.addfile(info)
            elif source == "symlink":
                info.type, info.linkname = tarfile.SYMTYPE, "/bin/sh"
                archive.addfile(info)
            else:
                data = pathlib.Path(source).read_bytes()
                info.size, info.mode = len(data), 0o755
                archive.addfile(info, io.BytesIO(data))
    tarball = out / name
    tarball.write_bytes(raw.getvalue())
    (out / f"{name}.sha256").write_text(f"{hashlib.sha256(raw.getvalue()).hexdigest()}  {name}\n")
    return tarball


@unittest.skipUnless(sys.platform.startswith("linux") and shutil.which("curl"), "the installer targets Linux")
class InstallerTest(Base):
    def setUp(self):
        super().setUp()
        self.arch = host_arch()
        self.top = f"ish-0.2.1-{self.arch}-unknown-linux-musl"
        self.name = f"{self.top}.tar.gz"
        self.release = self.root / "rel/v0.2.1"
        self.bin = self.root / "bin"

    def install(self, path=None):
        env = dict(os.environ, ISH_VERSION="0.2.1", ISH_INSTALL_DIR=str(self.bin),
                   ISH_RELEASE_BASE=f"file://{self.root / 'rel'}")
        if path is not None:
            env["PATH"] = path
        return subprocess.run([shutil.which("sh"), str(INSTALL)], env=env, capture_output=True, text=True, errors="replace")

    def assert_refused(self, done, message):
        self.assertNotEqual(done.returncode, 0, done.stdout)
        self.assertIn(message, done.stderr)
        # Nothing installed and no partial file left behind.
        self.assertEqual(sorted(p.name for p in self.bin.iterdir()) if self.bin.exists() else [], [])

    def test_installs_the_released_layout(self):
        done = self.package(self.release, arch=self.arch)
        self.assertEqual(done.returncode, 0, done.stderr)
        done = self.install()
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(sorted(p.name for p in self.bin.iterdir()), ["ish"])
        self.assertEqual((self.bin / "ish").stat().st_mode & 0o777, 0o755)
        self.assertEqual((self.bin / "ish").read_bytes(), (self.root / "ish").read_bytes())
        self.assertIn("ish 0.2.1 installed to", done.stdout)

    def test_refuses_a_wrong_checksum(self):
        self.package(self.release, arch=self.arch)
        (self.release / f"{self.name}.sha256").write_text("0" * 64 + f"  {self.name}\n")
        self.assert_refused(self.install(), "sha256 mismatch")

    def test_refuses_an_empty_checksum(self):
        self.package(self.release, arch=self.arch)
        (self.release / f"{self.name}.sha256").write_text("")
        self.assert_refused(self.install(), "holds no sha256")

    def test_refuses_without_a_checksum_tool(self):
        self.package(self.release, arch=self.arch)
        # A PATH with every command the installer needs except sha256sum and shasum.
        path = self.root / "path"
        path.mkdir()
        for tool in ("sh", "curl", "tar", "gzip", "mktemp", "uname", "mkdir", "cp", "chmod", "mv", "rm"):
            found = shutil.which(tool)
            if found:
                (path / tool).symlink_to(found)
        (self.release / f"{self.name}.sha256").write_text("")
        self.assert_refused(self.install(path=str(path)), "neither sha256sum nor shasum")

    def test_refuses_another_layout(self):
        self.release.mkdir(parents=True)
        binary = self.root / "ish"
        fake_elf(binary, 62 if self.arch == "x86_64" else 183)
        lic = HERE.parent / "LICENSE"
        for label, members, message in [
            ("members at the root", [("ish", binary), ("LICENSE", lic)], f"holds no {self.top}/ish"),
            ("ish a symlink", [(self.top, None), (f"{self.top}/ish", "symlink")], "is not a regular file"),
            ("ish a folder", [(self.top, None), (f"{self.top}/ish", None)], "is not a regular file"),
        ]:
            with self.subTest(label):
                write_tarball(self.release, self.name, members)
                self.assert_refused(self.install(), message)

    def test_a_failure_keeps_the_installed_ish(self):
        self.package(self.release, arch=self.arch)
        self.assertEqual(self.install().returncode, 0)
        before = (self.bin / "ish").read_bytes()
        broken = self.root / "broken"
        fake_elf(broken, 62 if self.arch == "x86_64" else 183, text="ish 9.9.9")
        write_tarball(self.release, self.name, [(self.top, None), (f"{self.top}/ish", broken)])
        done = self.install()
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("reports 'ish 9.9.9'", done.stderr)
        self.assertEqual(sorted(p.name for p in self.bin.iterdir()), ["ish"])
        self.assertEqual((self.bin / "ish").read_bytes(), before)


if __name__ == "__main__":
    unittest.main()
