"""Java: a pull reads the stream's handle id before Rust pins the handle; the stream's cell stays reachable until the call returned.

A collection cannot be made to fall between the two, so the generated SDK's template is read."""

import unittest
from pathlib import Path

PULLS = Path(__file__).resolve().parents[2] / "generator" / "emit" / "java" / "PullQueue.java"


class PullKeepsItsStreamTests(unittest.TestCase):
    def test_the_stream_is_fenced_around_the_native_pull(self):
        source = PULLS.read_text(encoding="utf-8")
        asked = source[source.index("private JsonNode ask("):source.index("private T hand(")]
        self.assertIn("finally { java.lang.ref.Reference.reachabilityFence(stream); }", asked)


if __name__ == "__main__":
    unittest.main()
