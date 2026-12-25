"""The published crates build and install no test executable."""

import fnmatch
import pathlib
import tomllib
import unittest

CRATES = pathlib.Path(__file__).resolve().parent.parent / "crates"


class PublishedCratesTest(unittest.TestCase):
    def test_no_executable_behind_the_test_hooks_is_published(self):
        hooked = []
        for manifest in sorted(CRATES.glob("*/Cargo.toml")):
            data = tomllib.loads(manifest.read_text(encoding="utf-8"))
            excluded = data["package"].get("exclude", [])
            for binary in data.get("bin", []):
                if "test-hooks" not in binary.get("required-features", []):
                    continue
                hooked.append(binary["name"])
                # Cargo leaves a target out of the published manifest when the package lacks its file, and so must every
                # test that runs it, or the published tests would not compile.
                self.assertIn(binary["path"], excluded, f"{manifest}: {binary['name']}")
                program = f'CARGO_BIN_EXE_{binary["name"]}'
                for test in manifest.parent.glob("tests/*.rs"):
                    if program in test.read_text(encoding="utf-8"):
                        relative = test.relative_to(manifest.parent).as_posix()
                        self.assertTrue(any(fnmatch.fnmatch(relative, pattern) for pattern in excluded), relative)
        self.assertEqual(hooked, ["ish-stand-in-engine"])


if __name__ == "__main__":
    unittest.main()
