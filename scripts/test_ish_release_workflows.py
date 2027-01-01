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
    def test_every_publish_job_needs_the_check_of_every_registry(self):
        publishing = [name for name in jobs(RELEASE) if name.startswith("publish-") and name != "publish-release"]
        self.assertEqual(len(publishing), 6, publishing)
        for name in publishing:
            with self.subTest(name):
                needs = re.search(r"(?m)^    needs: \[(.*)\]$", job(RELEASE, name)).group(1).split(", ")
                self.assertIn("check-registries", needs)
        check = job(RELEASE, "check-registries")
        self.assertIn("scripts/verify_release_registries.py preflight ", check)
        # No condition and no tolerated failure: GitHub then skips every publish job when this one does not succeed.
        self.assertNotRegex(check, r"(?m)^\s+(if|continue-on-error):")
        for name in publishing:
            self.assertNotRegex(job(RELEASE, name), r"(?m)^    if:")

    def test_conformance_tests_the_library_the_packages_bundle(self):
        action = (WORKFLOWS.parent / "actions/parity-setup/action.yml").read_text(encoding="utf-8")
        self.assertIn("run: python scripts/build_native_library.py build --out target/bundled\n", action)
        self.assertIn("ISH_PREBUILT_LIBRARY: ${{ env.ISH_NATIVE_LIBRARY }}", action)
        self.assertNotRegex(action, r"(?m)^\s*(?:run: )?cargo build ")
        libraries = re.findall(r"\blibrary: (\S+?)[,}\n]", PARITY)
        self.assertEqual(len(libraries), 8, libraries)
        for library in libraries:
            self.assertTrue(library.startswith("target/bundled/"), library)
        self.assertEqual(PARITY.count("ISH_NATIVE_LIBRARY: ${{ github.workspace }}/${{ matrix.library }}"), 2)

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

    def test_releasing_says_that_conformance_is_a_run_of_its_own(self):
        text = " ".join((HERE.parent / "RELEASING.md").read_text(encoding="utf-8").split())
        self.assertNotIn("inside that CI run", text)
        self.assertNotIn("CI's `conformance` job", text)
        self.assertIn("`.github/workflows/parity.yml` runs on the same push to `main`, beside CI", text)
        self.assertIn("let both CI and the conformance workflow (**Cross-SDK Behavioral Parity**) finish", text)

    def test_the_signing_step_is_told_whether_a_signature_is_required(self):
        signing = job(RELEASE, "sign-binaries").split('sign_ish_release.py sign')[0].rsplit("\n      - ", 1)[1]
        self.assertIn("REQUIRE_SIGNED_RELEASE: ${{ vars.REQUIRE_SIGNED_RELEASE }}", signing)
        self.assertIn("`REQUIRE_SIGNED_RELEASE`", (HERE.parent / "RELEASING.md").read_text(encoding="utf-8"))

    def test_every_filtered_cargo_test_checks_that_a_test_ran(self):
        """`cargo test <filter>` succeeds when the filter matches nothing."""
        takes_a_value = ("-p", "--package", "--target", "--features", "--test", "--test-threads", "--manifest-path")
        checked = 0
        for workflow in sorted(WORKFLOWS.glob("*.yml")):
            text = workflow.read_text(encoding="utf-8")
            for step in re.split(r"(?m)^(?=      - )", text):
                for line in re.findall(r"(?m)^\s*(?:(?:- )?run: )?(?:python3? scripts/own_home\.py --refuse -- )?(cargo test .*)$", step):
                    words = line.split("|")[0].replace("2>&1", "").split()[2:]
                    filters = [word for before, word in zip([""] + words, words)
                               if not word.startswith("-") and before not in takes_a_value]
                    if not filters:
                        continue
                    with self.subTest(f"{workflow.name}: {line}"):
                        log = re.search(r'\| tee "\$RUNNER_TEMP/([\w-]+)\.log"', line)
                        self.assertIsNotNone(log, "its output is not kept")
                        name = log.group(1)
                        counted = rf'grep -\w+ .test result: ok\\?\. [^\n]*passed. "\$RUNNER_TEMP/{name}\.log"'
                        looped = rf'for log in [\w -]*\b{name}\b[\w -]*; do\n\s*grep -Eq .test result: ok[^\n]*"\$RUNNER_TEMP/\$log\.log"'
                        self.assertRegex(step, f"{counted}|{looped}")
                    checked += 1
        self.assertGreaterEqual(checked, 6)

    def test_every_job_that_reads_the_workspace_generates_it_with_the_pinned_toolchain(self):
        """publish_crates.py and verify_release_registries.py run `cargo metadata`; the SDK crate's sources are generated."""
        reading = [name for name in jobs(RELEASE)
                   if re.search(r"publish_crates\.py|verify_release_registries\.py wait ", job(RELEASE, name))]
        self.assertEqual(reading, ["publish-crates", "verify-registries"])
        for name in reading:
            body = job(RELEASE, name)
            first = re.search(r"publish_crates\.py|verify_release_registries\.py wait ", body).start()
            for needed in ("sdks/generator/generate.py", "uses: dtolnay/rust-toolchain@", "toolchain: ${{ env.RUST_TOOLCHAIN }}"):
                with self.subTest(f"{name}: {needed}"):
                    self.assertIn(needed, body[:first])

    def test_a_release_commit_main_has_moved_past_is_not_skipped(self):
        guard = job(RELEASE, "guard")
        self.assertNotIn("github.event.workflow_run.head_sha == github.sha", guard)
        self.assertIn("MAIN_SHA: ${{ github.sha }}\n        run: python3 scripts/release_guard.py\n", guard)

    def test_maven_remembers_its_deployment_between_attempts(self):
        maven = job(RELEASE, "publish-maven")
        # The record that an upload is about to start is kept before the request is sent.
        steps = ["pattern: ish-maven-upload-started-*", "pattern: ish-maven-deployment", "publish_maven_central.py decide",
                 "publish_maven_central.py record", "name: ish-maven-upload-started-${{ steps.prepared.outputs.version }}",
                 "publish_maven_central.py upload",
                 "name: ish-maven-deployment", "publish_maven_central.py wait"]
        self.assertEqual(sorted(steps, key=maven.index), steps)
        self.assertNotIn("curl ", maven)
        self.assertIn("GH_TOKEN: ${{ github.token }}", maven.split("publish_maven_central.py decide")[0])

    def test_the_go_tag_job_needs_nothing_the_ci_run_keeps_only_for_days(self):
        """A release approved or re-run after CI's artifacts expired must still make the Go tags."""
        tag, prepare = job(RELEASE, "publish-go-tag"), job(RELEASE, "prepare")
        self.assertNotIn("run-id:", tag)
        self.assertIn("name: ish-release-test-hooks", tag)
        kept = re.search(r"(?s)name: ish-release-test-hooks\n(.*?)(?=\n\n|\n      - |\Z)", prepare).group(1)
        self.assertIn("path: dist/test-hooks/libish_core.so", kept)
        self.assertIn("retention-days: 90", kept)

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

    def test_ci_runs_every_tour_program_where_its_sdk_is_tested(self):
        tour = HERE.parent / "sdks/conformance/tour"
        jobs_of = {"python": "python-tests", "typescript": "typescript-native-package", "go": "go-sdk",
                   "csharp": "csharp-sdk", "java": "java-sdk", "rust": "rust"}
        self.assertEqual({path.name for path in tour.iterdir() if path.is_dir() and not path.name.startswith("__")}, set(jobs_of))
        for language, name in jobs_of.items():
            with self.subTest(language):
                steps = [step for step in re.split(r"(?m)^      - ", job(CI, name))
                         if re.search(rf"tour/run_tour\.py --langs {language}$", step, re.M)]
                self.assertEqual(len(steps), 1)
                self.assertRegex(steps[0], r"(?m)^        if: matrix\.platform == 'linux-x86_64'")
                self.assertNotIn("continue-on-error", steps[0])

    def test_ci_runs_every_sdk_gate_test_in_one_of_its_two_parts(self):
        """One part names files and the other runs the folder without them: the two lists are the same."""
        gates = job(CI, "sdk-gates")
        ignored = re.findall(r"(?m)^ +--ignore=(\S+)$", gates)
        named = re.findall(r"(?m)^ +(\.\./\S+/test_\w+\.py)$", gates)
        self.assertEqual(named, ignored)
        self.assertTrue(named)
        for name in named:
            self.assertTrue((HERE.parent / name.removeprefix("../../")).is_file(), name)
        self.assertRegex(gates, r"(?m)^ +\.\./\.\./sdks/conformance/tests$")


if __name__ == "__main__":
    unittest.main()
