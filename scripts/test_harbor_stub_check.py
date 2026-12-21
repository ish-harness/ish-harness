import hashlib
import json
import os
import pathlib
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import harbor_stub_check as check  # noqa: E402

NAME = "ish-0.2.1-x86_64-unknown-linux-musl.tar.gz"
GOOD = {
    "schema_version": "ATIF-v1.6",
    "steps": [
        {"step_id": 1, "source": "user", "message": "hi"},
        {"step_id": 2, "source": "agent", "message": "stub answer"},
    ],
}


class Base(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = pathlib.Path(self.tmp.name)


class TarballTest(Base):
    def make(self, name=NAME, digest=None):
        tar = self.dir / name
        tar.write_bytes(b"payload")
        recorded = digest or hashlib.sha256(b"payload").hexdigest()
        (self.dir / (name + ".sha256")).write_text("%s  %s\n" % (recorded, name))
        return tar

    def test_finds_and_verifies(self):
        tar = self.make()
        self.assertEqual(check.find_tarball(self.dir), tar)

    def test_other_architecture_is_ignored(self):
        self.make("ish-0.2.1-aarch64-unknown-linux-musl.tar.gz")
        with self.assertRaises(SystemExit):
            check.find_tarball(self.dir)

    def test_bad_checksum_and_missing_checksum_fail(self):
        self.make(digest="0" * 64)
        with self.assertRaises(SystemExit):
            check.find_tarball(self.dir)
        (self.dir / (NAME + ".sha256")).unlink()
        with self.assertRaises(SystemExit):
            check.find_tarball(self.dir)

    def test_two_tarballs_fail(self):
        self.make()
        self.make("ish-0.2.2-x86_64-unknown-linux-musl.tar.gz")
        with self.assertRaises(SystemExit):
            check.find_tarball(self.dir)


class TrajectoryTest(Base):
    def test_good_document(self):
        self.assertEqual(check.check_trajectory(GOOD, "stub answer"), [])

    def test_problems(self):
        self.assertTrue(check.check_trajectory([], "x"))
        self.assertIn("trajectory has no steps", check.check_trajectory({"schema_version": "ATIF-v1.6", "steps": []}, "x"))
        self.assertTrue(check.check_trajectory({"schema_version": "other", "steps": GOOD["steps"]}, "stub answer"))
        only_user = {"schema_version": "ATIF-v1.6", "steps": [GOOD["steps"][0]]}
        self.assertTrue(any("agent step" in p for p in check.check_trajectory(only_user, "hi")))
        self.assertTrue(any("not found" in p for p in check.check_trajectory(GOOD, "absent text")))

    def trial(self, result, trajectory=None, raw=None):
        trial = self.dir / "jobs" / "job" / "trial"
        (trial / "agent").mkdir(parents=True)
        (trial / "result.json").write_text(json.dumps(result))
        if trajectory is not None:
            (trial / "agent" / "trajectory.json").write_text(json.dumps(trajectory))
        if raw is not None:
            (trial / "agent" / "trajectory.json").write_text(raw)
        return trial

    def test_find_trials(self):
        trial = self.trial({}, GOOD)
        self.assertEqual(check.find_trials(self.dir / "jobs"), [trial])

    def test_trial_failures(self):
        self.assertTrue(any("missing" in p for p in check.check_trial(self.trial({}), "stub answer")))

    def test_trial_exception_and_bad_json(self):
        trial = self.trial({"exception_info": {"type": "Boom"}}, raw="{not json")
        problems = check.check_trial(trial, "stub answer")
        self.assertTrue(any("raised" in p for p in problems))
        self.assertTrue(any("not JSON" in p for p in problems))


class FilesTest(Base):
    def test_task_and_agent_files(self):
        task = check.write_task(self.dir)
        for rel in ("instruction.md", "task.toml", "environment/Dockerfile", "tests/test.sh"):
            self.assertTrue((task / rel).is_file(), rel)
        self.assertTrue(os.access(task / "tests" / "test.sh", os.X_OK))
        agent = check.write_agent(self.dir)
        compile(agent.read_text(), str(agent), "exec")

    def test_cli_rejects_missing_tarball(self):
        proc = subprocess.run(
            [sys.executable, os.path.join(HERE, "harbor_stub_check.py"), "--tarball-dir", str(self.dir), "--base-url", "http://x/v1"],
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("expected exactly one", proc.stderr)


if __name__ == "__main__":
    unittest.main()
