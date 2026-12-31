#!/usr/bin/env python3
"""Tests of scripts/verify_release_registries.py (run: python3 -m unittest -v scripts/test_verify_release_registries.py)."""

from __future__ import annotations

import base64
import hashlib
import http.client
import io
import json
import subprocess
import sys
import tarfile
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_release_registries as registries  # noqa: E402

VERSION = "0.2.1"
SHA = "a" * 40
MANIFEST = {"version": VERSION, "pypi": ["ish_harness-0.2.1.tar.gz", "ish_harness-0.2.1-py3-none-win_amd64.whl"],
            "npm": ["ish-harness-0.2.1.tgz"], "nuget": ["Ish.Harness.0.2.1.nupkg"],
            "maven": ["ish-harness-0.2.1.jar", "ish-harness-0.2.1.pom"]}


def nupkg(entries: dict[str, bytes]) -> bytes:
    out = io.BytesIO()
    with zipfile.ZipFile(out, "w") as package:
        for name, data in entries.items():
            package.writestr(name, data)
    return out.getvalue()


def crate(name: str, commit: str | None) -> bytes:
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode="w:gz") as archive:
        if commit is not None:
            data = json.dumps({"git": {"sha1": commit}, "path_in_vcs": f"crates/{name}"}).encode()
            info = tarfile.TarInfo(f"{name}-{VERSION}/.cargo_vcs_info.json")
            info.size = len(data)
            archive.addfile(info, io.BytesIO(data))
    return out.getvalue()


class Prepared(unittest.TestCase):
    """The files a release prepared, and the registries' answers for them."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.prepared = Path(self.temp.name)
        self.files = {}
        for folder, names in (("pypi", MANIFEST["pypi"]), ("npm", MANIFEST["npm"]), ("java", MANIFEST["maven"])):
            for name in names:
                (self.prepared / folder).mkdir(exist_ok=True)
                self.files[name] = f"bytes of {name}".encode()
                (self.prepared / folder / name).write_bytes(self.files[name])
        (self.prepared / "nuget").mkdir()
        self.package = nupkg({"Ish.Harness.nuspec": b"<package/>", "lib/net10.0/Ish.Harness.dll": b"dll"})
        (self.prepared / "nuget" / MANIFEST["nuget"][0]).write_bytes(self.package)

    def tearDown(self):
        self.temp.cleanup()

    def served(self) -> dict[str, tuple[int, bytes]]:
        npm = "sha512-" + base64.b64encode(hashlib.sha512(self.files["ish-harness-0.2.1.tgz"]).digest()).decode()
        table = {
            f"https://pypi.org/pypi/ish-harness/{VERSION}/json": (200, json.dumps({"urls": [
                {"filename": name, "digests": {"sha256": hashlib.sha256(self.files[name]).hexdigest()}} for name in MANIFEST["pypi"]]}).encode()),
            f"https://registry.npmjs.org/ish-harness/{VERSION}": (200, json.dumps({"dist": {"integrity": npm}}).encode()),
            # nuget.org adds its repository signature: the comparison leaves it out.
            f"https://api.nuget.org/v3-flatcontainer/ish.harness/{VERSION}/ish.harness.{VERSION}.nupkg": (200, nupkg({
                "Ish.Harness.nuspec": b"<package/>", "lib/net10.0/Ish.Harness.dll": b"dll", ".signature.p7s": b"signature"})),
        }
        for name in MANIFEST["maven"]:
            table[f"{registries.MAVEN_PATH}/{VERSION}/{name}.sha1"] = (200, hashlib.sha1(self.files[name]).hexdigest().encode())
        for name in ("ish-core", "ish-harness"):
            table[f"https://crates.io/api/v1/crates/{name}/{VERSION}"] = (200, b"{}")
            table[f"https://static.crates.io/crates/{name}/{name}-{VERSION}.crate"] = (200, crate(name, SHA))
        return table

    def state(self, name, table):
        get = lambda url: table.get(url, (404, b""))  # noqa: E731
        if name == "crates":
            return registries.crates(MANIFEST, self.prepared, get, SHA, names=["ish-core", "ish-harness"])
        return registries.CHECKS[name](MANIFEST, self.prepared, get, SHA)

class Registries(Prepared):
    def test_an_answer_that_breaks_off_is_an_outage_and_not_a_crash(self):
        class Broken(io.BytesIO):
            status = 200

            def __init__(self, error):
                super().__init__()
                self.error = error

            def read(self, *_):
                raise self.error

        for error in (ConnectionResetError(), http.client.IncompleteRead(b"half"), http.client.RemoteDisconnected("gone")):
            with self.subTest(type(error).__name__):
                with mock.patch.object(registries.urllib.request, "urlopen", return_value=Broken(error)):
                    self.assertEqual(registries.fetch("https://example.invalid/a.crate"), (0, b""))
                with mock.patch.object(registries.urllib.request, "urlopen", side_effect=error):
                    self.assertEqual(registries.fetch("https://example.invalid/a.crate"), (0, b""))

    def test_a_crate_the_api_knows_of_before_its_file_is_served_is_still_waited_for(self):
        table = self.served()
        del table[f"https://static.crates.io/crates/ish-core/ish-core-{VERSION}.crate"]
        state = self.state("crates", table)
        self.assertEqual((state.missing, state.different), (["ish-core"], []))

    def test_a_crate_file_without_a_commit_is_another_crate(self):
        table = self.served()
        table[f"https://static.crates.io/crates/ish-core/ish-core-{VERSION}.crate"] = (200, crate("ish-core", None))
        state = self.state("crates", table)
        self.assertEqual(state.missing, [])
        self.assertEqual(len(state.different), 1, state.different)

    def test_what_the_registries_serve_from_this_release_is_the_same(self):
        for name in ("pypi", "npm", "nuget", "maven", "crates"):
            state = self.state(name, self.served())
            self.assertEqual((state.missing, state.different), ([], []), name)

    def test_a_registry_without_the_version_lacks_everything(self):
        for name, count in (("pypi", 2), ("npm", 1), ("nuget", 1), ("maven", 2), ("crates", 2)):
            state = self.state(name, {})
            self.assertEqual((len(state.missing), state.different), (count, []), name)

    def test_a_version_built_from_something_else_is_a_difference_not_a_skip(self):
        table = self.served()
        table[f"https://pypi.org/pypi/ish-harness/{VERSION}/json"] = (200, json.dumps({"urls": [
            {"filename": MANIFEST["pypi"][0], "digests": {"sha256": "0" * 64}},
            {"filename": "ish_harness-0.2.1-py3-none-any.whl", "digests": {"sha256": "1" * 64}}]}).encode())
        table[f"https://registry.npmjs.org/ish-harness/{VERSION}"] = (200, json.dumps({"dist": {"integrity": "sha512-other"}}).encode())
        table[f"https://api.nuget.org/v3-flatcontainer/ish.harness/{VERSION}/ish.harness.{VERSION}.nupkg"] = (200, nupkg({
            "Ish.Harness.nuspec": b"<package/>", "lib/net10.0/Ish.Harness.dll": b"another dll"}))
        table[f"{registries.MAVEN_PATH}/{VERSION}/ish-harness-0.2.1.jar.sha1"] = (200, b"0" * 40)
        table[f"https://static.crates.io/crates/ish-core/ish-core-{VERSION}.crate"] = (200, crate("ish-core", "b" * 40))
        table[f"https://static.crates.io/crates/ish-harness/ish-harness-{VERSION}.crate"] = (200, crate("ish-harness", None))
        expected = {"pypi": 2, "npm": 1, "nuget": 1, "maven": 1, "crates": 2}
        for name, count in expected.items():
            state = self.state(name, table)
            self.assertEqual(len(state.different), count, (name, state))
        self.assertEqual(self.state("pypi", table).missing, [MANIFEST["pypi"][1]], "a file PyPI lacks is still published")

    def test_an_outage_is_an_error_not_a_missing_version(self):
        with self.assertRaises(RuntimeError):
            self.state("npm", {f"https://registry.npmjs.org/ish-harness/{VERSION}": (503, b"")})
        found = registries.states(MANIFEST, self.prepared, lambda url: (0, b""), "x", {"npm": registries.npm})
        self.assertTrue(found["npm"].missing, "the wait treats an outage as not served yet")

    def unreadable_answers(self):
        whole = crate("ish-core", SHA)
        return (("maven", f"{registries.MAVEN_PATH}/{VERSION}/ish-harness-0.2.1.jar.sha1", (b"", b"<html>busy</html>")),
                ("crates", f"https://static.crates.io/crates/ish-core/ish-core-{VERSION}.crate", (b"", b"busy", whole[:len(whole) // 2])),
                ("pypi", f"https://pypi.org/pypi/ish-harness/{VERSION}/json", (b"", b"<html>")),
                ("npm", f"https://registry.npmjs.org/ish-harness/{VERSION}", (b"", b"<html>")),
                ("nuget", f"https://api.nuget.org/v3-flatcontainer/ish.harness/{VERSION}/ish.harness.{VERSION}.nupkg", (b"", b"busy")))

    def test_an_answer_that_cannot_be_read_is_waited_for(self):
        for name, url, bodies in self.unreadable_answers():
            for body in bodies:
                with self.subTest(name, body=body[:20]):
                    table = {**self.served(), url: (200, body)}
                    check = registries.CHECKS[name]
                    if name == "crates":
                        def check(manifest, prepared, get, source_sha):
                            return registries.crates(manifest, prepared, get, source_sha, names=["ish-core", "ish-harness"])
                    found = registries.states(MANIFEST, self.prepared, table.get, SHA, {name: check})[name]
                    self.assertEqual((len(found.missing), found.different), (1, []), found)
                    self.assertIn("unreadable answer", found.missing[0])


class Preflight(Prepared):
    """Every registry asked before any upload; crates.io with the two crates of the table."""

    def run_preflight(self, table):
        def crates(manifest, prepared, get, source_sha):
            return registries.crates(manifest, prepared, get, source_sha, names=["ish-core", "ish-harness"])

        checks = {name: registries.CHECKS[name] for name in ("pypi", "npm", "nuget", "maven")}
        checks["crates"] = crates
        errors = io.StringIO()
        with mock.patch("sys.stderr", errors), mock.patch("sys.stdout", io.StringIO()):
            code = registries.preflight(MANIFEST, self.prepared, lambda url: table.get(url, (404, b"")), SHA, checks)
        return code, errors.getvalue()

    def test_nothing_published_passes(self):
        self.assertEqual(self.run_preflight({}), (0, ""))

    def test_a_part_published_by_this_build_passes_so_that_a_re_run_finishes_it(self):
        served = self.served()
        self.assertEqual(self.run_preflight(served), (0, ""))
        for registry in ("pypi.org", "registry.npmjs.org", "nuget.org", "maven", "crates.io"):
            with self.subTest(registry):
                part = {url: answer for url, answer in served.items() if registry in url}
                self.assertEqual(self.run_preflight(part), (0, ""))

    def test_one_registry_with_another_commits_build_stops_the_release(self):
        table = {f"https://crates.io/api/v1/crates/ish-core/{VERSION}": (200, b"{}"),
                 f"https://static.crates.io/crates/ish-core/ish-core-{VERSION}.crate": (200, crate("ish-core", "b" * 40))}
        code, errors = self.run_preflight(table)
        self.assertEqual(code, 1)
        self.assertIn("published from " + "b" * 40, errors)
        self.assertIn("release the next version", errors)
        code, errors = self.run_preflight({f"https://registry.npmjs.org/ish-harness/{VERSION}":
                                           (200, json.dumps({"dist": {"integrity": "sha512-other"}}).encode())})
        self.assertEqual(code, 1)
        self.assertIn("release the next version", errors)

    def test_a_registry_with_an_answer_that_cannot_be_read_fails_and_says_so(self):
        for url in (f"{registries.MAVEN_PATH}/{VERSION}/{MANIFEST['maven'][0]}.sha1",
                    f"https://static.crates.io/crates/ish-core/ish-core-{VERSION}.crate"):
            with self.subTest(url=url):
                table = {f"https://crates.io/api/v1/crates/ish-core/{VERSION}": (200, b"{}"), url: (200, b"")}
                code, errors = self.run_preflight(table)
                self.assertEqual(code, 1)
                self.assertIn("unreadable answer", errors)
                self.assertNotIn("release the next version", errors)

    def test_a_registry_that_does_not_answer_fails_instead_of_passing(self):
        for url in (f"https://registry.npmjs.org/ish-harness/{VERSION}", f"https://pypi.org/pypi/ish-harness/{VERSION}/json",
                    f"https://crates.io/api/v1/crates/ish-core/{VERSION}",
                    f"{registries.MAVEN_PATH}/{VERSION}/{MANIFEST['maven'][0]}.sha1"):
            for status in (0, 503, 429):
                with self.subTest(url=url, status=status):
                    code, errors = self.run_preflight({url: (status, b"")})
                    self.assertEqual(code, 1)
                    self.assertIn("cannot be asked", errors)
                    self.assertNotIn("next version", errors)

    def test_it_asks_every_registry_a_release_publishes_to(self):
        self.assertEqual(set(registries.PREFLIGHT), set(registries.CHECKS))


class GoTags(unittest.TestCase):
    """The tags against a local bare repository that stands in for origin."""

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        self.origin, self.clone = root / "origin.git", root / "clone"
        subprocess.run(["git", "init", "-q", "--bare", str(self.origin)], check=True)
        subprocess.run(["git", "init", "-q", str(self.clone)], check=True)
        self.git("remote", "add", "origin", str(self.origin))
        patch = mock.patch.object(registries, "ROOT", self.clone)
        patch.start()
        self.addCleanup(patch.stop)
        self.source = self.commit("source")
        self.release = self.commit("approved")
        self.trees = registries.go_trees(self.release)

    def git(self, *arguments):
        identity = ["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "tag.gpgSign=false", "-c", "commit.gpgSign=false"]
        done = subprocess.run(["git", *identity, *arguments], cwd=self.clone, check=True, capture_output=True, text=True)
        return done.stdout.strip()

    def commit(self, content):
        for module in registries.GO_MODULES:
            (self.clone / module).mkdir(parents=True, exist_ok=True)
            (self.clone / module / "go.mod").write_text(content)
        self.git("add", "-A")
        self.git("commit", "-q", "-m", content)
        return self.git("rev-parse", "HEAD")

    def tag(self, commit):
        for module in registries.GO_MODULES:
            self.git("tag", "-f", "-a", f"{module}/v{VERSION}", "-m", "t", commit)
            self.git("push", "-q", "-f", "origin", f"refs/tags/{module}/v{VERSION}")

    def state(self):
        return registries.go_tags({"version": VERSION, "go_trees": self.trees}, None, None, self.source)

    def test_the_generated_commit_passes_and_absent_tags_are_waited_for(self):
        self.assertEqual(len(self.state().missing), len(registries.GO_MODULES))
        self.tag(self.release)
        state = self.state()
        self.assertEqual((state.missing, state.different), ([], []))

    def test_a_tag_with_another_module_tree_or_parent_is_a_difference(self):
        self.git("checkout", "-q", "--detach", self.source)
        self.tag(self.commit("something else"))
        self.assertEqual(len(self.state().different), len(registries.GO_MODULES))
        # The approved module content, on a commit that is not a child of the approved source.
        self.git("checkout", "-q", "--detach", self.release)
        self.git("commit", "-q", "--allow-empty", "-m", "later")
        self.tag(self.git("rev-parse", "HEAD"))
        different = self.state().different
        self.assertEqual(len(different), len(registries.GO_MODULES))
        self.assertIn("not the approved source", different[0])


    def test_before_the_tag_job_a_tag_must_sit_on_the_source_and_hold_this_builds_library(self):
        with tempfile.TemporaryDirectory() as temp:
            prepared = Path(temp)
            name = "linux-amd64/native/linux-x86_64/libish_core.so"
            (prepared / "go-native" / name).parent.mkdir(parents=True)
            (prepared / "go-native" / name).write_bytes(b"this build")
            manifest = {"version": VERSION, "go_native": [name]}

            def state():
                return registries.go_sources(manifest, prepared, None, self.source)

            self.assertEqual((len(state().missing), state().different), (len(registries.GO_MODULES), []))
            self.git("checkout", "-q", "--detach", self.source)
            library = self.clone / "sdks/go/native" / name
            library.parent.mkdir(parents=True)
            library.write_bytes(b"this build")
            self.git("add", "-A")
            self.git("commit", "-q", "-m", "generated")
            self.tag(self.git("rev-parse", "HEAD"))
            self.assertEqual((state().missing, state().different), ([], []))
            (prepared / "go-native" / name).write_bytes(b"another build")
            self.assertEqual(len(state().different), 1, state().different)
            (prepared / "go-native" / name).write_bytes(b"this build")
            self.git("commit", "-q", "--allow-empty", "-m", "of another commit")
            self.tag(self.git("rev-parse", "HEAD"))
            self.assertEqual(len(state().different), len(registries.GO_MODULES))


if __name__ == "__main__":
    unittest.main()
