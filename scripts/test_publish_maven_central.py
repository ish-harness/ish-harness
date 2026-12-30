"""publish_maven_central.py never uploads a coordinate Central may already hold."""

import hashlib
import json
import pathlib
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import publish_maven_central as central  # noqa: E402

MANIFEST = {"version": "0.2.1", "maven": ["ish-harness-0.2.1.jar", "ish-harness-0.2.1.pom"]}


class MavenTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = pathlib.Path(temp.name)
        (self.root / "java").mkdir()
        for name in MANIFEST["maven"]:
            (self.root / "java" / name).write_bytes(name.encode())
        self.state = self.root / "state/deployment-id"
        self.visible, self.published, self.deployments = [], False, {}
        # The first attempt of a release run; GitHub holds no record of an upload unless a test says so.
        self.records = (200, json.dumps({"total_count": 0}).encode())
        patch = mock.patch.dict("os.environ", {"MAVEN_CENTRAL_USERNAME": "u", "MAVEN_CENTRAL_PASSWORD": "p", "GH_TOKEN": "t",
                                               "GITHUB_REPOSITORY": "o/r", "GITHUB_RUN_ATTEMPT": "1", "GITHUB_API_URL": ""})
        patch.start()
        self.addCleanup(patch.stop)
        # What happens at Central while decide waits: nothing, unless a test says so.
        self.waited, self.meanwhile = [], lambda: None
        sleep = mock.patch.object(central.time, "sleep", lambda seconds: (self.waited.append(seconds), self.meanwhile()))
        sleep.start()
        self.addCleanup(sleep.stop)

    def get(self, url):
        name = url.rsplit("/", 1)[1].removesuffix(".sha1")
        return (200, hashlib.sha1(name.encode()).hexdigest().encode()) if name in self.visible else (404, b"")

    def post(self, method, url, headers, body):
        if url.startswith("https://api.github.com/"):
            self.assertEqual(url, "https://api.github.com/repos/o/r/actions/artifacts?name=ish-maven-upload-started-0.2.1&per_page=1")
            return self.records
        if "/published?" in url:
            return 200, json.dumps({"published": self.published}).encode()
        if "/upload?" in url:
            return 201, b"dep-1\n"
        identifier = url.rsplit("=", 1)[1]
        if identifier not in self.deployments:
            return 404, b""
        return 200, json.dumps({"deploymentState": self.deployments[identifier]}).encode()

    def decide(self, given=""):
        return central.decide(MANIFEST, self.root, self.state, given, self.get, self.post)

    def test_an_upload_is_remembered_and_polled_instead_of_repeated(self):
        self.assertEqual(self.decide(), (True, False))
        bundle = self.root / "bundle.zip"
        bundle.write_bytes(b"zip")
        central.upload(bundle, self.state, self.post)
        self.assertEqual(self.state.read_text(), "dep-1\n")
        for running in central.RUNNING:
            self.deployments["dep-1"] = running
            self.assertEqual(self.decide(), (False, True), running)
        self.deployments["dep-1"] = "PUBLISHED"
        self.assertEqual(self.decide(), (False, False), "published, the mirror lags")
        central.wait(self.state, self.post, attempts=1, seconds=0)

    def test_a_given_deployment_id_is_asked_about(self):
        self.deployments["dep-9"] = "PUBLISHING"
        self.assertEqual(self.decide("dep-9"), (False, True))
        self.assertEqual(self.state.read_text(), "dep-9\n")

    def test_only_a_failed_deployment_is_uploaded_again(self):
        self.deployments["dep-2"] = "FAILED"
        self.assertEqual(self.decide("dep-2"), (True, False))
        with self.assertRaisesRegex(SystemExit, "HTTP 404"):
            self.decide("unknown")

    def test_partial_visibility_is_never_an_upload(self):
        self.visible = MANIFEST["maven"][:1]
        with self.assertRaisesRegex(SystemExit, "incomplete"):
            self.decide()
        self.published = True
        self.assertEqual(self.decide(), (False, False), "indexing delay")
        self.visible = []
        self.assertEqual(self.decide(), (False, False), "published and not yet indexed at all")

    def started(self):
        central.record(MANIFEST, "c" * 40, self.state)

    def test_the_first_attempt_uploads_without_waiting(self):
        self.assertEqual(self.decide(), (True, False))
        self.assertEqual(self.waited, [])

    def test_the_record_of_an_upload_names_commit_version_and_time(self):
        self.started()
        written = json.loads(self.state.with_name("upload-started").read_text())
        self.assertEqual((written["commit"], written["version"]), ("c" * 40, "0.2.1"))
        self.assertIn("time", written)

    def test_an_upload_whose_answer_was_lost_is_not_sent_again(self):
        """A record and no ID, nothing served and not published yet, because Central is still validating the first upload."""
        self.started()

        def arrives():
            self.published = len(self.waited) >= 10

        self.meanwhile = arrives
        self.assertEqual(self.decide(), (False, False))
        self.assertEqual(len(self.waited), 10)

    def test_files_that_show_while_waiting_end_it(self):
        self.started()
        self.meanwhile = lambda: setattr(self, "visible", list(MANIFEST["maven"]))
        self.assertEqual(self.decide(), (False, False))
        self.assertEqual(len(self.waited), 1)

    def test_a_rerun_without_a_record_waits_the_whole_time_before_it_uploads(self):
        with mock.patch.dict("os.environ", {"GITHUB_RUN_ATTEMPT": "2"}):
            self.assertEqual(self.decide(), (True, False))
        self.assertEqual(sum(self.waited), 30 * 60)

    def test_another_runs_record_or_no_answer_about_it_waits(self):
        for records in [(200, b'{"total_count": 1}'), (403, b""), (200, b"half"), (200, b"{}")]:
            with self.subTest(records):
                self.records, self.waited[:] = records, []
                self.assertEqual(self.decide(), (True, False))
                self.assertEqual(sum(self.waited), 30 * 60)
        for missing in ("GH_TOKEN", "GITHUB_REPOSITORY", "GITHUB_RUN_ATTEMPT"):
            with self.subTest(missing), mock.patch.dict("os.environ", {missing: ""}):
                self.waited[:] = []
                self.assertEqual(self.decide(), (True, False))
                self.assertEqual(sum(self.waited), 30 * 60)

    def test_a_known_deployment_is_not_waited_for_here(self):
        self.started()
        self.deployments["dep-2"] = "FAILED"
        self.assertEqual(self.decide("dep-2"), (True, False))
        self.assertEqual(self.waited, [])

    def test_an_outage_uploads_nothing(self):
        for get, post in [(lambda url: (503, b""), self.post), (self.get, lambda *request: (500, b""))]:
            with self.assertRaises((SystemExit, RuntimeError)):
                central.decide(MANIFEST, self.root, self.state, "", get, post)


if __name__ == "__main__":
    unittest.main()
