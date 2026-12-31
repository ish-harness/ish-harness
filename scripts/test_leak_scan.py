import io
import json
import os
import subprocess
import sys
import tarfile
import tempfile
import unittest

SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "leak_scan.py")


def make_tarball(path, members):
    with tarfile.open(path, "w:gz") as archive:
        for name, data in members.items():
            info = tarfile.TarInfo(name)
            info.size = len(data)
            archive.addfile(info, io.BytesIO(data))


def run(*args):
    return subprocess.run([sys.executable, SCRIPT, *args], capture_output=True, text=True)


class LeakScanTest(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.tasks = os.path.join(self.dir.name, "tasks.json")
        with open(self.tasks, "w") as handle:
            json.dump(
                [
                    {"name": "planted-task-name-7431", "instruction": "Make the frobnicator idempotent across restarts", "answer": "patch-answer-9921"},
                    {"name": "other-task"},
                ],
                handle,
            )

    def test_finds_a_planted_task_string_in_a_tarball(self):
        tarball = os.path.join(self.dir.name, "ish.tar.gz")
        make_tarball(tarball, {"ish": b"\x7fELF...binary...with planted-task-name-7431 inside...", "LICENSE": b"Apache"})
        done = run(self.tasks, "--tarball", tarball)
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
        self.assertIn("planted-task-name-7431", done.stdout)
        self.assertIn("ish.tar.gz: ish", done.stdout)

    def test_reports_nothing_for_a_clean_tarball(self):
        tarball = os.path.join(self.dir.name, "clean.tar.gz")
        make_tarball(tarball, {"ish": b"\x7fELF...a clean binary...", "LICENSE": b"Apache"})
        done = run(self.tasks, "--tarball", tarball)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn("0 matches", done.stdout)

    def test_finds_task_text_and_answers_in_prompt_text(self):
        text = os.path.join(self.dir.name, "prompt.txt")
        with open(text, "w") as handle:
            handle.write("You are an agent. Make the frobnicator idempotent across restarts.")
        done = run(self.tasks, "--text", text)
        self.assertEqual(done.returncode, 1)
        self.assertIn("frobnicator", done.stdout)

    def test_nothing_to_scan_is_a_usage_error(self):
        self.assertEqual(run(self.tasks).returncode, 2)

    def test_line_and_jsonl_task_lists(self):
        lines = os.path.join(self.dir.name, "tasks.txt")
        with open(lines, "w") as handle:
            handle.write("a-task-name-here\n")
        text = os.path.join(self.dir.name, "t.txt")
        with open(text, "w") as handle:
            handle.write("xx a-task-name-here yy")
        self.assertEqual(run(lines, "--text", text).returncode, 1)
        jsonl = os.path.join(self.dir.name, "tasks.jsonl")
        with open(jsonl, "w") as handle:
            handle.write(json.dumps({"name": "a-task-name-here"}) + "\n")
        self.assertEqual(run(jsonl, "--text", text).returncode, 1)

    def test_finds_needles_that_json_escapes(self):
        needles = ['say "planted" here', "a\\planted\\path", "planted first\nplanted second", "planted caf\u00e9 text"]
        tasks = os.path.join(self.dir.name, "escaped.json")
        with open(tasks, "w") as handle:
            json.dump(needles, handle)
        for index, needle in enumerate(needles):
            for name, content in (
                ("settings.json", json.dumps({"prompt": f"x {needle} y"}, indent=2)),
                ("log.jsonl", json.dumps({"a": 1}) + "\n" + json.dumps({needle: 1}) + "\n"),
                ("embedded.bin", "\x7fELF " + json.dumps(needle, ensure_ascii=False) + " tail"),
                ("slashed.json", json.dumps([needle]).replace("p", "\\u0070")),
            ):
                text = os.path.join(self.dir.name, name)
                with open(text, "w", encoding="utf-8") as handle:
                    handle.write(content)
                done = run(tasks, "--text", text)
                self.assertEqual(done.returncode, 1, f"{index} {name}: {done.stdout}{done.stderr}")

    def test_a_member_name_that_is_not_utf8_is_scanned(self):
        for name, status in (("bad-\udcff", 0), ("planted-task-name-7431-\udcff", 1)):
            tarball = os.path.join(self.dir.name, f"{status}.tar.gz")
            make_tarball(tarball, {name: b"clean"})
            done = run(self.tasks, "--tarball", tarball)
            self.assertEqual(done.returncode, status, done.stdout + done.stderr)

    def test_a_broken_input_has_a_status_of_its_own(self):
        text = os.path.join(self.dir.name, "t.txt")
        with open(text, "w") as handle:
            handle.write("clean")
        for content in (b'["lone surrogate \\ud800 here"]', b"\xff\xfe not utf-8 at all"):
            tasks = os.path.join(self.dir.name, "broken.json")
            with open(tasks, "wb") as handle:
                handle.write(content)
            done = run(tasks, "--text", text)
            self.assertEqual(done.returncode, 3, done.stdout + done.stderr)


if __name__ == "__main__":
    unittest.main()
