"""The workflows that build, sign and publish the `ish` archives agree with each other and with package_ish_release.py."""

import pathlib
import re
import sys
import unittest

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import package_ish_release as packager  # noqa: E402

WORKFLOWS = HERE.parent / ".github/workflows"
BUILD = (WORKFLOWS / "ish-binaries.yml").read_text(encoding="utf-8")
RELEASE = (WORKFLOWS / "release-all.yml").read_text(encoding="utf-8")
MATRIX = re.compile(r"- \{ platform: (\S+), os: (\S+), target: (\S+) \}")


def job(text, name):
    """The text of one job, from its key to the next key of the same depth."""
    return re.search(rf"(?ms)^  {re.escape(name)}:\n(.*?)(?=^  \S|\Z)", text).group(1)


class IshReleaseWorkflowsTest(unittest.TestCase):
    def test_every_macos_and_windows_target_is_built_and_signed_on_the_same_runners(self):
        built, signed = MATRIX.findall(job(BUILD, "build")), MATRIX.findall(job(RELEASE, "sign-binaries"))
        self.assertEqual(sorted(target for _, _, target in built),
                         sorted(target for target in packager.TARGETS if packager.system_of(target) != "linux"))
        self.assertEqual(built, signed)
        started = MATRIX.findall(job(RELEASE, "start-linux")) + signed
        self.assertEqual(sorted(target for _, _, target in started), sorted(packager.TARGETS))

    def test_the_release_requires_every_archive(self):
        prepare = job(RELEASE, "prepare")
        platforms = ["linux-x86_64", "linux-aarch64"] + [platform for platform, _, _ in MATRIX.findall(job(BUILD, "build"))]
        self.assertEqual(sorted(re.findall(r"'ish-tarball-([^'*]+)'", prepare)), sorted(platforms))
        for target in packager.TARGETS:
            self.assertIn(f'"{target}{packager.suffix_of(target)}"', prepare)

    def test_nothing_is_published_before_every_binary_is_signed_and_started(self):
        self.assertIn("needs: [approve, prepare, start-linux, sign-binaries]", job(RELEASE, "binaries"))
        publishing = re.findall(r"(?m)^  (publish-[a-z-]+):$", RELEASE)
        self.assertEqual(len(publishing), 7)
        for name in publishing:
            with self.subTest(name):
                needs = re.search(r"(?m)^    needs: \[(.*)\]$", job(RELEASE, name)).group(1).split(", ")
                self.assertIn("binaries", needs)

    def test_the_binaries_are_built_with_the_release_toolchain(self):
        pin = r'(?m)^  RUST_TOOLCHAIN: "([^"]+)"$'
        self.assertEqual(re.findall(pin, BUILD), re.findall(pin, RELEASE))


if __name__ == "__main__":
    unittest.main()
