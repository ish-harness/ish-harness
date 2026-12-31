"""The TypeScript package's build-native.mjs leaves a prebuilt library's bytes alone on macOS (the package check compares them
with the tested library) and signs only a library it built itself. It runs under node, told that the system is macOS, with a
`codesign` that records what it was asked and, like the real one, rewrites a file it signs."""

import json
import os
import pathlib
import subprocess
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
TEMPLATE = ROOT / "sdks/generator/emit/typescript/build-native.mjs.txt"
LIBRARY = "libish_core.dylib"


@unittest.skipIf(sys.platform == "win32", "the stand-ins for codesign and cargo are POSIX scripts")
class BuildNativeSigningTest(unittest.TestCase):
    def run_script(self, temporary, prebuilt):
        root = pathlib.Path(temporary)
        script = root / "sdks/typescript/scripts/build-native.mjs"
        script.parent.mkdir(parents=True)
        files = {"linux": "libish_core.so", "macos": LIBRARY, "windows": "ish_core.dll"}
        architectures = {"x64": "x86_64", "arm64": "aarch64"}
        script.write_text(TEMPLATE.read_text(encoding="utf-8").replace("%%FILES%%", json.dumps(files))
                          .replace("%%ARCHITECTURES%%", json.dumps(architectures)), encoding="utf-8")
        built = root / "target/release" / LIBRARY
        built.parent.mkdir(parents=True)
        built.write_bytes(b"tested library")
        calls = root / "codesign.calls"
        calls.write_text("")
        tools = root / "tools"
        tools.mkdir()
        for name, body in (("codesign", 'echo "$@" >> "$CALLS"\nfor last; do :; done\n'
                                        'case "$*" in *--sign*) echo signature >> "$last";; esac\n'),
                           ("cargo", "exit 0\n")):
            (tools / name).write_text(f"#!/bin/sh\n{body}")
            (tools / name).chmod(0o755)
        mac = root / "mac.mjs"
        mac.write_text('Object.defineProperty(process, "platform", { value: "darwin" });\n')
        env = {**os.environ, "PATH": f"{tools}{os.pathsep}{os.environ['PATH']}", "CALLS": str(calls),
               "CARGO_TARGET_DIR": str(root / "target"), "ISH_PREBUILT_LIBRARY": str(built) if prebuilt else ""}
        subprocess.run(["node", "--import", mac.as_uri(), str(script)], env=env, check=True, capture_output=True)
        [packaged] = (root / "sdks/typescript/native").glob(f"macos-*/{LIBRARY}")
        return packaged.read_bytes(), calls.read_text().splitlines()

    def test_a_prebuilt_library_is_packaged_byte_for_byte_and_its_signature_checked(self):
        with tempfile.TemporaryDirectory() as temporary:
            packaged, calls = self.run_script(temporary, prebuilt=True)
        self.assertEqual(packaged, b"tested library")
        self.assertEqual(len(calls), 1, calls)
        self.assertTrue(calls[0].startswith("--verify "), calls)

    def test_a_library_built_here_is_signed(self):
        with tempfile.TemporaryDirectory() as temporary:
            packaged, calls = self.run_script(temporary, prebuilt=False)
        self.assertEqual(packaged, b"tested librarysignature\n")
        self.assertEqual(len(calls), 1, calls)
        self.assertIn("--sign", calls[0])


if __name__ == "__main__":
    unittest.main()
