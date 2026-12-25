"""stage_go_release.py stages the generator's files and the manifest's libraries, and nothing else under sdks/go."""

import pathlib
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import stage_go_release as release  # noqa: E402

LIBRARIES = [f"{module}/native/x/lib" for module in ("darwin-arm64", "linux-amd64", "linux-arm64", "windows-amd64")]
GENERATED = ["sdks/go/go.mod", "sdks/go/ish/agent.go"]


class StageTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = pathlib.Path(temp.name)
        self.git("init", "-q")
        for path in [*GENERATED, *(f"sdks/go/native/{library}" for library in LIBRARIES),
                     # Ignored files a runner may hold: a leftover, a credential, a built program.
                     "sdks/go/ish/stray.go", "sdks/go/native/linux-amd64/token.env", "sdks/go/cmd/conformance/conformance"]:
            (self.root / path).parent.mkdir(parents=True, exist_ok=True)
            (self.root / path).write_text(path)
        (self.root / ".gitignore").write_text("/sdks/go/\n")

    def git(self, *arguments):
        return subprocess.run(["git", *arguments], cwd=self.root, check=True, capture_output=True, text=True).stdout

    def test_only_the_allowlist_is_staged(self):
        staged = release.stage(self.root, GENERATED, LIBRARIES)
        self.assertEqual(sorted(staged), sorted([*GENERATED, *(f"sdks/go/native/{library}" for library in LIBRARIES)]))

    def test_a_missing_file_or_a_dirty_index_stops(self):
        with self.assertRaisesRegex(SystemExit, "missing"):
            release.stage(self.root, [*GENERATED, "sdks/go/ish/absent.go"], LIBRARIES)
        self.git("add", "-f", "sdks/go/ish/stray.go")
        with self.assertRaisesRegex(SystemExit, "already holds"):
            release.stage(self.root, GENERATED, LIBRARIES)

    def test_the_allowlist_is_what_the_generator_writes(self):
        outputs = release.generator_outputs()
        self.assertIn("sdks/go/go.mod", outputs)
        self.assertIn("sdks/go/ish/agent.go", outputs)
        self.assertEqual([path for path in outputs if not path.startswith("sdks/go/")], [])


if __name__ == "__main__":
    unittest.main()
