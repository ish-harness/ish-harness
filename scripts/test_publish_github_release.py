"""publish_github_release.py against a stand-in `gh`: create, finish an interrupted draft, check a published release."""

import json
import pathlib
import shutil
import sys
import unittest
from unittest import mock

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import package_ish_release as packager  # noqa: E402
import publish_github_release as release  # noqa: E402
from test_package_ish_release import fake_pe  # noqa: E402
from test_release_payload import VERSION, Archives, signed_pe  # noqa: E402

SOURCE, TAG = "a" * 40, f"v{VERSION}"
ENV = {"GITHUB_REPOSITORY": "o/r", "RELEASE_VERSION": VERSION, "SOURCE_SHA": SOURCE}
TARGET = "x86_64-pc-windows-msvc"
ARCHIVE = f"ish-{VERSION}-{TARGET}.zip"
# Stand-ins for the other five archives: real ones need their own binaries, which the packaging tests cover.
OTHERS = [f"ish-{VERSION}-{target}{packager.suffix_of(target)}" for target in packager.TARGETS if target != TARGET]


class GitHubReleaseTest(Archives):
    def setUp(self):
        super().setUp()
        self.archive("prepared/ish", TARGET, fake_pe)
        self.archive("release/ish", TARGET, signed_pe)
        ish = self.root / "release/ish"
        for name in OTHERS:
            (ish / name).write_bytes(name.encode())
            (ish / f"{name}.sha256").write_text(f"{packager.sha256_of(ish / name)}  {name}\n")
        self.names = sorted(path.name for path in ish.iterdir())
        (self.root / "release/assets.txt").write_text("".join(f"{name}\n" for name in self.names))
        (self.root / "release/notes.md").write_text("## Signing\n")
        (self.root / "release/signing.json").write_text(json.dumps([{"target": TARGET, "signed": True}]))
        self.published = self.root / "published"
        shutil.copytree(ish, self.published)
        self.view, self.tagged, self.calls = None, SOURCE, []

    def gh(self, arguments):
        self.calls.append(arguments)
        if arguments[0] == "api" and "matching-refs" in arguments[1]:
            refs = [{"ref": f"refs/tags/{TAG}", "object": {"type": "commit", "sha": self.tagged}}] if self.tagged else []
            return 0, json.dumps(refs), ""
        if arguments[0] == "api":
            return 0, json.dumps({"body": "generated"}), ""
        if arguments[1] == "view":
            return (1, "", "release not found") if self.view is None else (0, json.dumps(self.view), "")
        if arguments[1] == "download":
            shutil.copytree(self.published, arguments[arguments.index("--dir") + 1], dirs_exist_ok=True)
        return 0, "", ""

    def publish(self):
        release.publish(ENV, self.root / "release", self.root / "prepared", self.gh)

    def commands(self):
        return [call[1] for call in self.calls if call[0] == "release"]

    def existing(self, draft, target=SOURCE, names=None):
        names = self.names if names is None else names
        self.view = {"isDraft": draft, "targetCommitish": target, "assets": [{"name": name} for name in names]}

    def test_an_absent_release_is_created_at_the_approved_commit(self):
        self.tagged = ""
        self.publish()
        self.assertEqual(self.commands(), ["view", "create"])
        self.assertEqual(self.calls[-1][self.calls[-1].index("--target") + 1], SOURCE)

    def test_an_interrupted_draft_is_completed_without_a_manual_step(self):
        self.tagged = ""
        self.existing(draft=True, names=self.names[:3])
        self.publish()
        self.assertEqual(self.commands(), ["view", "upload", "edit"])
        upload, edit = [call for call in self.calls if call[:2] in (["release", "upload"], ["release", "edit"])]
        self.assertIn("--clobber", upload)
        self.assertIn("--draft=false", edit)

    def test_a_draft_of_another_commit_or_with_other_files_is_refused(self):
        self.tagged = ""
        for draft in ({"target": "b" * 40}, {"names": ["stray.exe"]}):
            with self.subTest(draft):
                self.existing(draft=True, **draft)
                with self.assertRaises(SystemExit):
                    self.publish()
                self.assertNotIn("edit", self.commands())

    def test_a_tag_on_another_commit_stops_even_a_published_release(self):
        self.tagged = "b" * 40
        self.existing(draft=False)
        with self.assertRaisesRegex(SystemExit, "not the approved source"):
            self.publish()

    def test_a_published_release_of_the_tested_files_passes(self):
        self.existing(draft=False)
        self.publish()

    def test_a_published_signed_binary_must_be_the_approved_one(self):
        def unrelated(path):
            signed_pe(path)
            data = bytearray(path.read_bytes())
            data[0x300] ^= 1
            path.write_bytes(data)

        # Internally consistent (it matches its own sha256), but another binary.
        other = self.archive("unrelated", TARGET, unrelated)
        shutil.copy(other, self.published / ARCHIVE)
        shutil.copy(f"{other}.sha256", self.published / f"{ARCHIVE}.sha256")
        self.existing(draft=False)
        with self.assertRaisesRegex(SystemExit, "not the approved binary"):
            self.publish()


if __name__ == "__main__":
    unittest.main()
