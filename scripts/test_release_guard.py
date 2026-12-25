"""release_guard.py: only the head of main is released, and a commit main has moved past is not skipped quietly."""

import base64
import json
import pathlib
import sys
import types
import unittest
import unittest.mock

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import release_guard as guard  # noqa: E402

SHA, HEAD = "a" * 40, "b" * 40
AUTOMATIC = {"REPOSITORY": "o/r", "EVENT_NAME": "workflow_run", "SOURCE_SHA": SHA, "MAIN_SHA": SHA}
MANUAL = {**AUTOMATIC, "EVENT_NAME": "workflow_dispatch"}
MOVED = {**AUTOMATIC, "MAIN_SHA": HEAD}


def api(tags=(), version="0.2.1"):
    def get(path, pages=False):
        if "matching-refs" in path:
            return [{"ref": f"refs/tags/{tag}"} for tag in tags]
        return {"content": base64.b64encode(f'[workspace.package]\nversion = "{version}"\n'.encode()).decode()}
    return get


class GuardTest(unittest.TestCase):
    def test_the_head_of_main_is_released(self):
        self.assertFalse(guard.state(AUTOMATIC, api()))
        self.assertFalse(guard.state(MANUAL, api(tags=["v0.1.0"])))

    def test_an_unreleased_commit_main_has_moved_past_fails_and_says_what_to_run(self):
        for env in (MOVED, {**MOVED, "EVENT_NAME": "workflow_dispatch"}):
            with self.assertRaises(SystemExit) as failed:
                guard.state(env, api(tags=["v0.1.0"]))
            for words in ("v0.2.1 was not released", SHA, HEAD, "gh workflow run release-all.yml --ref main"):
                self.assertIn(words, str(failed.exception))

    def test_it_ends_quietly_only_when_there_was_nothing_to_release(self):
        for env in (AUTOMATIC, MOVED):
            self.assertTrue(guard.state(env, api(tags=["v0.2.1"])))
            self.assertTrue(guard.state(env, api(tags=["v0.3.0"])))
        with self.assertRaisesRegex(SystemExit, "superseded"):
            guard.state(MANUAL, api(tags=["v0.3.0"]))
        self.assertFalse(guard.state(MANUAL, api(tags=["v0.2.1"])), "a manual run finishes a tagged release")

    def test_every_page_of_the_tags_is_read(self):
        def gh(command, **_):
            pages = [[{"ref": "refs/tags/v0.1.0"}], [{"ref": "refs/tags/v0.2.1"}]]
            if "--paginate" not in command:
                answer = pages[0]
            else:
                answer = pages if "--slurp" in command else None
            return types.SimpleNamespace(returncode=0, stdout=json.dumps(answer), stderr="")

        with unittest.mock.patch.object(guard.subprocess, "run", gh):
            found = guard.gh_api("repos/o/r/git/matching-refs/tags/v", pages=True)
        self.assertEqual([ref["ref"] for ref in found], ["refs/tags/v0.1.0", "refs/tags/v0.2.1"])


if __name__ == "__main__":
    unittest.main()
