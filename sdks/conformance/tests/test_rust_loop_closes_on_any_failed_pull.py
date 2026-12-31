"""Rust: a loop's pull that fails closes the stream whichever way it failed, the call itself included.

A call of the library cannot be made to fail from a test, so the generated SDK's template is read."""

import unittest
from pathlib import Path

RUNTIME = Path(__file__).resolve().parents[2] / "generator" / "emit" / "rust" / "runtime.rs"


class LoopPullTests(unittest.TestCase):
    def test_no_failed_call_of_a_loop_returns_before_the_close(self):
        source = RUNTIME.read_text(encoding="utf-8")
        loops = source[source.index("pub(crate) fn loop_next<"):source.index("pub(crate) async fn next_async<")]
        self.assertIn(".await.map(Some);", loops)
        self.assertNotIn(".await?;\n        let (answer", loops)
        self.assertNotIn("raw_call(self.operation, &request)?", loops)
        self.assertIn("ish_core::ffi::failed_call(", source[source.index("fn loop_answer("):])


if __name__ == "__main__":
    unittest.main()
