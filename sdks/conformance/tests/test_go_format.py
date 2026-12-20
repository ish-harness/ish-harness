"""sdks/generator/targets/go.py: the Go sources are written as gofmt writes them, or generation fails; never unformatted."""

import sys
import unittest
from pathlib import Path
from unittest import mock

GENERATOR = Path(__file__).resolve().parents[2] / "generator"
sys.path.insert(0, str(GENERATOR))
sys.path.insert(0, str(GENERATOR / "describe"))
sys.path.insert(0, str(GENERATOR / "emit"))

from targets import go  # noqa: E402


class GofmtTests(unittest.TestCase):
    def test_a_machine_without_gofmt_fails_the_go_target_with_a_clear_message(self):
        with mock.patch.object(go.shutil, "which", return_value=None):
            with self.assertRaises(SystemExit) as raised:
                go.gofmt("package x\nfunc  f( ){}\n", "x.go")
        message = str(raised.exception)
        self.assertIn("gofmt", message)
        self.assertIn("--skip-target go", message)

    def test_a_file_that_is_not_go_needs_no_gofmt(self):
        with mock.patch.object(go.shutil, "which", return_value=None):
            self.assertEqual(go.gofmt("module x\n", "go.mod"), "module x\n")

    @unittest.skipIf(go.shutil.which("gofmt") is None, "gofmt is not installed")
    def test_go_sources_come_out_as_gofmt_writes_them(self):
        self.assertEqual(go.gofmt("package x\nfunc  f( ){}\n", "x.go"), "package x\n\nfunc f() {}\n")


if __name__ == "__main__":
    unittest.main()
