"""stage_go_release.py stages the generator's files and the manifest's libraries, and nothing else under sdks/go."""

import pathlib
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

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

    def test_four_libraries_or_none(self):
        for libraries in (LIBRARIES[:3], [*LIBRARIES, "linux-riscv64/native/x/lib"]):
            with self.assertRaisesRegex(SystemExit, "expected 4 native libraries"):
                release.stage(self.root, GENERATED, libraries)

    def test_a_path_outside_the_go_modules_stops(self):
        # Both files exist, so only the check of the path can refuse them.
        for outside in ("README.md", ".github/workflows/ci.yml"):
            (self.root / outside).parent.mkdir(parents=True, exist_ok=True)
            (self.root / outside).write_text(outside)
        with self.assertRaisesRegex(SystemExit, "not under sdks/go: .*README.md"):
            release.stage(self.root, [*GENERATED, "README.md"], LIBRARIES)
        with self.assertRaisesRegex(SystemExit, "not under sdks/go: .*ci.yml"):
            release.stage(self.root, GENERATED, [*LIBRARIES[:3], "../../../.github/workflows/ci.yml"])
        self.assertEqual(self.git("diff", "--cached", "--name-only"), "")

    def test_a_link_in_the_place_of_a_library_stops(self):
        library = self.root / "sdks/go/native" / LIBRARIES[0]
        library.unlink()
        library.symlink_to(self.root / "sdks/go/native" / LIBRARIES[1])
        with self.assertRaisesRegex(SystemExit, "missing or not a regular file: .*darwin-arm64"):
            release.stage(self.root, GENERATED, LIBRARIES)

    def test_a_staged_tree_that_is_not_the_release_stops(self):
        real = release.git

        def one_more(root, *arguments):
            out = real(root, *arguments)
            return out + "sdks/go/ish/stray.go\0" if arguments[:2] == ("diff", "--cached") and "-z" in arguments else out

        def one_less(root, *arguments):
            out = real(root, *arguments)
            return out.replace("sdks/go/go.mod\0", "") if arguments[0] == "ls-files" else out

        with mock.patch.object(release, "git", one_more), self.assertRaisesRegex(SystemExit, "unexpected .*stray.go.*lacking \\[\\]"):
            release.stage(self.root, GENERATED, LIBRARIES)
        self.git("rm", "-r", "-q", "--cached", ".")
        with mock.patch.object(release, "git", one_less), self.assertRaisesRegex(SystemExit, "unexpected \\[\\], lacking .*go.mod"):
            release.stage(self.root, GENERATED, LIBRARIES)

    def test_the_allowlist_is_what_the_generator_writes(self):
        outputs = release.generator_outputs()
        self.assertIn("sdks/go/go.mod", outputs)
        self.assertIn("sdks/go/ish/agent.go", outputs)
        self.assertEqual([path for path in outputs if not path.startswith("sdks/go/")], [])


if __name__ == "__main__":
    unittest.main()
