"""Tests of sign_ish_release.py that need no certificate: what is refused, what is reported, and the assembled release set."""

import json
import os
import pathlib
import subprocess
import sys
import tempfile
import tomllib
import unittest
from unittest import mock

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import package_ish_release as packager  # noqa: E402
import sign_ish_release as signer  # noqa: E402
from test_package_ish_release import fake_macho, fake_pe  # noqa: E402

VERSION = tomllib.loads((HERE.parent / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]["package"]["version"]
SIGN = HERE / "sign_ish_release.py"
VARIABLES = [name for names in signer.VARIABLES.values() for name in names]


def run(*args, **variables):
    env = {name: value for name, value in os.environ.items() if name not in VARIABLES and name not in ("GITHUB_OUTPUT", "REQUIRE_SIGNED_RELEASE")}
    env.update(variables)
    return subprocess.run([sys.executable, str(SIGN), *map(str, args)], capture_output=True, text=True, env=env)


class Base(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.root = pathlib.Path(self.dir.name)


class SignTest(Base):
    def test_without_a_certificate_nothing_is_called_signed(self):
        binary = self.root / "ish"
        binary.write_bytes(b"as built")
        for target, words in [("aarch64-apple-darwin", "ad-hoc signed, not notarized"), ("x86_64-pc-windows-msvc", "unsigned")]:
            with self.subTest(target):
                done = run("sign", "--binary", binary, "--target", target)
                self.assertEqual(done.returncode, 0, done.stderr)
                self.assertIn("signed=false\nnotarized=false\n", done.stdout)
                self.assertIn(words, done.stdout)
                self.assertEqual(binary.read_bytes(), b"as built")

    def test_a_required_signature_refuses_to_leave_a_binary_unsigned(self):
        binary = self.root / "ish"
        binary.write_bytes(b"as built")
        for target in ("aarch64-apple-darwin", "x86_64-pc-windows-msvc"):
            with self.subTest(target):
                done = run("sign", "--binary", binary, "--target", target, REQUIRE_SIGNED_RELEASE="true")
                self.assertNotEqual(done.returncode, 0)
                self.assertIn("nothing is released unsigned", done.stderr)
                self.assertNotIn("signed=false", done.stdout)
                for off in ("", "false"):
                    self.assertEqual(run("sign", "--binary", binary, "--target", target, REQUIRE_SIGNED_RELEASE=off).returncode, 0)
                # A value that means neither must not be read as "not required".
                done = run("sign", "--binary", binary, "--target", target, REQUIRE_SIGNED_RELEASE="yes")
                self.assertNotEqual(done.returncode, 0)
                self.assertIn("set it to true or false", done.stderr)

    def test_a_half_configured_certificate_stops(self):
        for target, name in [("aarch64-apple-darwin", "MACOS_CERTIFICATE_P12_BASE64"),
                             ("x86_64-pc-windows-msvc", "WINDOWS_CERTIFICATE_PASSWORD")]:
            with self.subTest(target):
                done = run("sign", "--binary", self.root / "ish", "--target", target, **{name: "hunter2"})
                self.assertNotEqual(done.returncode, 0)
                self.assertIn("half configured", done.stderr)
                self.assertNotIn("hunter2", done.stdout + done.stderr)

    def test_a_failing_tool_never_prints_its_command(self):
        with self.assertRaises(SystemExit) as failed:
            signer.tool("a step", [sys.executable, "-c", "import sys; sys.exit(3)", "hunter2"])
        self.assertIn("a step", str(failed.exception))
        self.assertNotIn("hunter2", str(failed.exception))

    def test_a_certificate_that_is_not_base64_stops(self):
        # The value is decoded before any signing tool is looked for, so this needs no signtool.
        done = run("sign", "--binary", self.root / "ish", "--target", "x86_64-pc-windows-msvc",
                   WINDOWS_CERTIFICATE_PFX_BASE64="!!!", WINDOWS_CERTIFICATE_PASSWORD="x")
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("is not base64", done.stderr)


    def windows_commands(self, *options):
        """The tools `sign` runs for a Windows binary, with the tools themselves replaced."""
        ran = []
        values = {"WINDOWS_CERTIFICATE_PFX_BASE64": "eA==", "WINDOWS_CERTIFICATE_PASSWORD": "x"}
        with mock.patch.dict(os.environ, values), mock.patch.object(signer, "find_signtool", return_value="signtool"), \
                mock.patch.object(signer, "tool", lambda step, command, env=None: ran.append(command) or ""):
            os.environ.pop("GITHUB_OUTPUT", None)
            signer.main(["sign", "--binary", str(self.root / "ish"), "--target", "x86_64-pc-windows-msvc", *options])
        return ran

    def test_only_the_self_test_accepts_an_untrusted_windows_certificate(self):
        signing, verifying = self.windows_commands()
        self.assertIn("/tr", signing)
        self.assertEqual(verifying[:4], ["signtool", "verify", "/pa", "/tw"])
        signing, checking = self.windows_commands("--self-test")
        self.assertNotIn("/tr", signing)
        self.assertEqual(checking[0], "pwsh")


class AssembleTest(Base):
    def archive(self, target, out, extra=b""):
        binary = self.root / "program"
        if "windows" in target:
            fake_pe(binary, 0xAA64 if target.startswith("aarch64") else 0x8664)
        elif "apple" in target:
            fake_macho(binary, 0x01000007 if target.startswith("x86_64") else 0x0100000C)
        else:
            raise AssertionError(target)
        binary.write_bytes(binary.read_bytes() + extra)
        done = subprocess.run([sys.executable, str(HERE / "package_ish_release.py"), "package", "--binary", str(binary),
                               "--target", target, "--version", VERSION, "--out", str(out)], capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stderr)

    def release(self, signed=()):
        prepared, results = self.root / "prepared", self.root / "signed"
        for target in signer.SIGNED_TARGETS:
            self.archive(target, prepared)
            folder = results / target
            folder.mkdir(parents=True)
            if target in signed:
                self.archive(target, folder, extra=b"signature")
            (folder / f"status-{target}.json").write_text(
                json.dumps({"target": target, "signed": target in signed, "notarized": target in signed and "apple" in target}))
        for target in packager.TARGETS:
            if target not in signer.SIGNED_TARGETS:
                # A Linux archive needs a static ELF and readelf; its own tests cover it, so here only its name counts.
                name = f"ish-{VERSION}-{target}.tar.gz"
                (prepared / name).write_bytes(b"linux")
                (prepared / f"{name}.sha256").write_text("")
        return prepared, results

    def assemble(self, prepared, results):
        verify = packager.verify
        stand_in = lambda archive: ([], []) if "linux" in archive.name else verify(archive)
        with mock.patch.object(packager, "verify", stand_in):
            return signer.main(["assemble", "--prepared", str(prepared), "--signed", str(results), "--out", str(self.root / "out")])

    def test_signed_archives_replace_the_tested_ones_and_the_notes_say_which(self):
        prepared, results = self.release(signed=("aarch64-apple-darwin",))
        self.assertEqual(self.assemble(prepared, results), 0)
        out = self.root / "out/ish"
        self.assertEqual(len(list(out.iterdir())), 12)
        name = f"ish-{VERSION}-aarch64-apple-darwin.tar.gz"
        self.assertEqual((out / name).read_bytes(), (results / "aarch64-apple-darwin" / name).read_bytes())
        self.assertNotEqual((out / name).read_bytes(), (prepared / name).read_bytes())
        notes = (self.root / "out/notes.md").read_text()
        self.assertIn("`aarch64-apple-darwin`: signed with a Developer ID certificate and notarized", notes)
        self.assertIn("`x86_64-apple-darwin`: **not signed with a Developer ID and not notarized**", notes)
        self.assertIn("`x86_64-pc-windows-msvc`: **not signed**", notes)
        # The file listing of the release says it too, and still names every file.
        assets = (self.root / "out/assets.txt").read_text().splitlines()
        self.assertEqual([line.partition("#")[0] for line in assets], sorted(p.name for p in out.iterdir()))
        labels = {line.partition("#")[0]: line.partition("#")[2] for line in assets if "#" in line}
        self.assertEqual(labels, {unsigned: f"{unsigned} (not signed)" for unsigned in (
            f"ish-{VERSION}-x86_64-apple-darwin.tar.gz", f"ish-{VERSION}-x86_64-pc-windows-msvc.zip", f"ish-{VERSION}-aarch64-pc-windows-msvc.zip")})

    def test_a_missing_signing_result_stops(self):
        prepared, results = self.release()
        next(results.rglob("status-*.json")).unlink()
        with self.assertRaises(SystemExit):
            self.assemble(prepared, results)

    def test_a_missing_binary_stops(self):
        prepared, results = self.release()
        (prepared / f"ish-{VERSION}-x86_64-pc-windows-msvc.zip").unlink()
        with self.assertRaises(SystemExit):
            self.assemble(prepared, results)

    def test_a_checksum_file_with_a_windows_line_end_stops(self):
        prepared, results = self.release()
        checksum = prepared / f"ish-{VERSION}-x86_64-pc-windows-msvc.zip.sha256"
        self.assertTrue(checksum.read_bytes().endswith(b".zip\n"))
        checksum.write_bytes(checksum.read_bytes().replace(b"\n", b"\r\n"))
        with self.assertRaises(SystemExit) as failed:
            self.assemble(prepared, results)
        self.assertIn(checksum.name, str(failed.exception))


class CheckTest(Base):
    def test_a_truncated_linux_binary_is_refused(self):
        readelf = self.root / "readelf"
        readelf.write_text("#!/bin/sh\necho 'There is no dynamic section in this file.'\n"
                           "echo 'readelf: Error: the dynamic segment offset + size exceeds the size of the file' >&2\n")
        readelf.chmod(0o755)
        binary = self.root / "ish"
        binary.write_bytes(b"\x7fELF".ljust(18, b"\0") + (62).to_bytes(2, "little"))
        with mock.patch.object(packager.shutil, "which", return_value=str(readelf)):
            problems = packager.elf_problems(binary, "x86_64-unknown-linux-musl")
        self.assertEqual(len(problems), 1)
        self.assertIn("readelf cannot read it", problems[0])

    def test_a_top_folder_with_another_mode_is_refused(self):
        self.assertEqual(packager.layout_problems([("top", "dir", 0o755, None, 0, 0)], "top", {}), [])
        self.assertEqual(packager.layout_problems([("top", "dir", 0o700, None, 0, 0)], "top", {}),
                         ["top has mode 700, expected 755"])


if __name__ == "__main__":
    unittest.main()
