"""C# and Java: a request whose thread cannot be started ends with that error, kept for the caller as a failing handler's is.

No host can make `Task.Factory.StartNew` fail on the default scheduler, so the generated SDK's template is read."""

import re
import unittest
from pathlib import Path

RUNTIME = Path(__file__).resolve().parents[2] / "generator" / "emit" / "csharp" / "Runtime.cs"
JAVA = Path(__file__).resolve().parents[2] / "generator" / "emit" / "java_calls.py"


class SpawnFailureTests(unittest.TestCase):
    def test_a_spawn_that_fails_ends_the_request_with_that_error(self):
        source = RUNTIME.read_text(encoding="utf-8")
        spawn = re.search(r"private void Spawn\(ulong id, .*?\n    }\n", source, re.S).group()
        handler = spawn[spawn.index("catch (Exception error)"):]
        self.assertIn("FailRequest(id, error);", handler)

    def test_a_java_stream_that_fails_to_start_keeps_its_error(self):
        source = JAVA.read_text(encoding="utf-8")
        handler = source[source.index("releases the opened handle"):][:200]
        self.assertIn("Errors.unheard(() -> stream.close());", handler)
        self.assertNotIn("addSuppressed", handler)


if __name__ == "__main__":
    unittest.main()
