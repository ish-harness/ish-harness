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
        patch = mock.patch.dict("os.environ", {"MAVEN_CENTRAL_USERNAME": "u", "MAVEN_CENTRAL_PASSWORD": "p"})
        patch.start()
        self.addCleanup(patch.stop)

    def get(self, url):
        name = url.rsplit("/", 1)[1].removesuffix(".sha1")
        return (200, hashlib.sha1(name.encode()).hexdigest().encode()) if name in self.visible else (404, b"")

    def post(self, method, url, headers, body):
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

    def test_an_outage_uploads_nothing(self):
        for get, post in [(lambda url: (503, b""), self.post), (self.get, lambda *request: (500, b""))]:
            with self.assertRaises((SystemExit, RuntimeError)):
                central.decide(MANIFEST, self.root, self.state, "", get, post)


if __name__ == "__main__":
    unittest.main()
