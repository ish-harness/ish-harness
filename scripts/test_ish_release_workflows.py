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
CI = (WORKFLOWS / "ci.yml").read_text(encoding="utf-8")
PARITY = (WORKFLOWS / "parity.yml").read_text(encoding="utf-8")
MATRIX = re.compile(r"- \{ platform: (\S+), os: (\S+), target: (\S+) \}")


def job(text, name):
    """The text of one job, from its key to the next key of the same depth."""
    return re.search(rf"(?ms)^  {re.escape(name)}:\n(.*?)(?=^  \S|\Z)", text).group(1)


def jobs(text):
    return re.findall(r"(?m)^  ([\w-]+):$", text[re.search(r"(?m)^jobs:$", text).end():])


def uploaded(text):
    """The names of the artifacts a workflow uploads, one for each value of a matrix key the name holds."""
    names = set()
    for name in jobs(text):
        body = job(text, name)
        for step in re.split(r"(?m)^ {4,6}- (?=\w+:)", body)[1:]:
            if not re.search(r"(?m)^\s*(?:- )?uses: actions/upload-artifact@", step):
                continue
            artifact = re.search(r"(?m)^ {8,}name: (\S.*)$", step).group(1)
            key = re.search(r"\$\{\{ matrix\.([\w-]+) \}\}", artifact)
            values = re.findall(rf"(?m)(?:^\s*(?:- )?|[{{,] *){key.group(1)}: ([\w.-]+)", body) if key else [None]
            names.update(artifact.replace(key.group(0), value) if key else artifact for value in values)
    return names


class IshReleaseWorkflowsTest(unittest.TestCase):
    def test_ci_builds_the_macos_and_windows_binaries(self):
        self.assertRegex(CI, r"(?m)^    uses: \./\.github/workflows/ish-binaries\.yml$")

    def test_ci_runs_the_release_script_tests_where_the_linux_archives_are_built(self):
        linux = job(CI, "ish-release-tarball")
        for name in ("test_package_ish_release.py", "test_sign_ish_release.py", "test_ish_release_workflows.py"):
            with self.subTest(name):
                self.assertRegex(linux, rf"python3 -m unittest [^\n]*scripts/{re.escape(name)}")

    def test_ci_starts_every_binary_and_exercises_the_signing_code(self):
        self.assertIn('python3 scripts/smoke_ish_binary.py "$bin" --version', job(CI, "ish-release-tarball"))
        build = job(BUILD, "build")
        self.assertIn('python3 scripts/smoke_ish_binary.py "$BINARY" --version', build)
        for system in ("macOS", "Windows"):
            with self.subTest(system):
                step = re.search(rf"(?s)- name: Signing works with a throw-away certificate, on a copy \({system}\)\n(.*?)(?=\n      - |\Z)", build)
                self.assertIn("--self-test", step.group(1))
        self.assertNotIn("--self-test", RELEASE)

    def test_every_artifact_the_release_requires_is_made_by_ci(self):
        required = re.findall(r"(?m)^ {14}'([\w-]+)',$", re.search(r"(?s)const required = \[(.*?)\];", RELEASE).group(1))
        self.assertGreater(len(required), 15)
        self.assertEqual(sorted(set(required) - uploaded(CI) - uploaded(BUILD)), [])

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

    def test_conformance_is_a_workflow_of_its_own_that_the_release_requires(self):
        self.assertNotIn("uses: ./.github/workflows/parity.yml", CI)
        self.assertIn("  push:\n    branches: [main]\n", PARITY)
        self.assertIn('workflows: ["CI", "Cross-SDK Behavioral Parity"]', RELEASE)
        prepare = job(RELEASE, "prepare")
        self.assertIn("parity.path !== '.github/workflows/parity.yml'", prepare)
        for platform in re.findall(r"(?m)^          - platform: (\S+)$", PARITY):
            self.assertIn(f"'Cross-SDK mock-LLM contracts ({platform})'", prepare)
        self.assertIn("'Compare conformance across supported platforms'", prepare)

    def test_a_release_commit_main_has_moved_past_is_not_skipped(self):
        guard = job(RELEASE, "guard")
        self.assertNotIn("github.event.workflow_run.head_sha == github.sha", guard)
        self.assertIn("MAIN_SHA: ${{ github.sha }}\n        run: python3 scripts/release_guard.py\n", guard)

    def test_maven_remembers_its_deployment_between_attempts(self):
        maven = job(RELEASE, "publish-maven")
        steps = ["pattern: ish-maven-deployment", "publish_maven_central.py decide", "publish_maven_central.py upload",
                 "name: ish-maven-deployment", "publish_maven_central.py wait"]
        self.assertEqual(sorted(steps, key=maven.index), steps)
        self.assertNotIn("curl ", maven)

    def test_the_go_tags_hold_only_the_allowlist_and_are_verified_by_content(self):
        tag = job(RELEASE, "publish-go-tag")
        self.assertIn("scripts/stage_go_release.py --manifest", tag)
        self.assertNotIn("git add", tag)
        self.assertIn("go_trees: ${{ steps.tags.outputs.go_trees }}", tag)
        self.assertIn('--go-trees "$GO_TREES"', job(RELEASE, "verify-registries"))

    def test_the_github_release_is_published_by_the_tested_script(self):
        published = job(RELEASE, "publish-release")
        self.assertIn("scripts/publish_github_release.py --release dist/release --prepared dist/prepared", published)
        self.assertIn("ref: ${{ needs.prepare.outputs.source_sha }}", published)

    def test_ci_checks_the_wheel_built_from_the_sdist(self):
        self.assertIn('python scripts/check_sdist_wheel.py "$RUNNER_TEMP"/sdist-wheel/*.whl', job(CI, "native-wheels"))

    def test_conformance_runs_every_part_of_every_platform_and_judges_them_together(self):
        parts, judge = job(PARITY, "conformance-parts"), job(PARITY, "sdk-conformance")
        work = re.findall(r'"(\d+)"', re.search(r"(?m)^        work: \[gates, (.*)\]$", parts).group(1))
        excluded = re.findall(r'(?m)^          - platform: (\S+)\n            work: "(\d+)"$', parts)
        counts = dict(re.findall(r"(?m)^          - \{platform: ([\w-]+), .*parts: (\d+)\}$", parts))
        self.assertEqual(dict(re.findall(r"(?m)^          - platform: (\S+)\n(?:            \w+: .*\n)*?            parts: (\d+)$", judge)), counts)
        self.assertEqual(sorted(counts), sorted(re.findall(r"[\w-]+", re.search(r"(?m)^        platform: \[(.*)\]$", parts).group(1))))
        self.assertEqual(len(counts), 4)
        for platform, count in counts.items():
            with self.subTest(platform):
                ran = [part for part in work if (platform, part) not in excluded]
                self.assertEqual(ran, [str(part) for part in range(1, int(count) + 1)])
        self.assertIn("--part ${{ matrix.work }}/${{ matrix.parts }} ", parts)
        self.assertIn("for part in $(seq 1 ${{ matrix.parts }}); do files+=", judge)
        self.assertIn('--merge "${files[@]}" --expect-parts ${{ matrix.parts }} --gates-from', judge)
        self.assertIn("    needs: conformance-parts\n", judge)
        self.assertIn("if: always() && needs.conformance-parts.result != 'success'", judge)
        self.assertNotIn("continue-on-error", parts + judge)

    def test_every_workflow_sets_the_same_toolchain_once(self):
        found = [re.findall(r'(?m)^  RUST_TOOLCHAIN: "([^"]+)"$', text) for text in (CI, PARITY, BUILD, RELEASE)]
        self.assertEqual(found, [found[0]] * 4)
        self.assertEqual(len(found[0]), 1)


    def test_the_readme_check_has_every_toolchain_it_builds_with(self):
        rust = job(CI, "rust")
        before = rust[:rust.index("python3 sdks/conformance/check_readme_quickstarts.py")]
        for action, version in (("go", 'go-version: "1.26"'), ("python", 'python-version: "3.12"'), ("node", 'node-version: "22"'),
                                ("dotnet", 'dotnet-version: "10.0.x"'), ("java", 'java-version: "25"')):
            with self.subTest(action):
                self.assertRegex(before, rf"uses: actions/setup-{action}@")
                self.assertIn(version, before)
        self.assertIn("uses: dtolnay/rust-toolchain@", before)

    def test_the_judge_reads_a_trace_of_the_gates_job_also_when_the_gates_called_nothing(self):
        record = PARITY.split("name: Record every response Rust returns in the parity run")[1].split("\n      - ")[0]
        self.assertIn('if [ "${{ matrix.work }}" = gates ]; then : > "$trace"; fi', record)
        # a part that ran cases writes its own: a missing one still fails the judge
        self.assertEqual(PARITY.count(': > "$trace"'), 1)


if __name__ == "__main__":
    unittest.main()
