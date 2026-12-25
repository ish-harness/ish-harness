"""release_guard.py: the commit a release run releases, and when that commit is superseded."""

import base64
import pathlib
import sys
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import release_guard as guard  # noqa: E402

SHA = "a" * 40
MANUAL = {"REPOSITORY": "o/r", "EVENT_NAME": "workflow_dispatch", "SOURCE_SHA": SHA, "CI_RUN_ID": "7"}
AUTOMATIC = {"REPOSITORY": "o/r", "EVENT_NAME": "workflow_run", "SOURCE_SHA": SHA, "HEAD_SHA": SHA}


def api(tags=(), version="0.2.1", main="0.2.1", compare="ahead"):
    def get(path):
        if "/compare/" in path:
            return {"status": compare}
        if "/actions/runs/7" in path:
            return {"head_sha": SHA}
        if "matching-refs" in path:
            return [{"ref": f"refs/tags/{tag}"} for tag in tags]
        value = main if path.endswith("ref=main") else version
        return {"content": base64.b64encode(f'[workspace.package]\nversion = "{value}"\n'.encode()).decode()}
    return get


class GuardTest(unittest.TestCase):
    def test_a_commit_main_has_moved_past_is_still_the_source(self):
        self.assertEqual(guard.source(AUTOMATIC, api(compare="ahead")), SHA)
        self.assertEqual(guard.source(MANUAL, api()), SHA, "a manual run releases the commit of the given CI run")
        self.assertFalse(guard.state(AUTOMATIC, api()))

    def test_a_commit_that_is_not_on_main_is_refused(self):
        for status in ("behind", "diverged"):
            with self.assertRaises(SystemExit):
                guard.source(AUTOMATIC, api(compare=status))

    def test_superseded_releases(self):
        self.assertTrue(guard.state(AUTOMATIC, api(main="0.2.2")), "main carries another version")
        self.assertFalse(guard.state(MANUAL, api(main="0.2.2")), "started by hand it is released")
        self.assertTrue(guard.state(AUTOMATIC, api(tags=["v0.3.0"])))
        with self.assertRaisesRegex(SystemExit, "superseded"):
            guard.state(MANUAL, api(tags=["v0.3.0"]))

    def test_a_tagged_version_ends_an_automatic_run_and_not_a_manual_one(self):
        self.assertTrue(guard.state(AUTOMATIC, api(tags=["v0.2.1"])))
        self.assertFalse(guard.state(MANUAL, api(tags=["v0.2.1", "v0.1.0"])))


if __name__ == "__main__":
    unittest.main()
