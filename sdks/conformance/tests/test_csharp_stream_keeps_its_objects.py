"""C#: `StreamAsync` composes and spawns on another thread; the agent and the overrides stay reachable until the run holds their handles.

A collection cannot be made to fall between the two calls, so the generated SDK's emitter is read."""

import unittest
from pathlib import Path

EMITTER = Path(__file__).resolve().parents[2] / "generator" / "emit" / "csharp_classes.py"


class StreamKeepsItsObjectsTests(unittest.TestCase):
    def test_the_agent_and_the_overrides_live_until_the_run_is_spawned(self):
        source = EMITTER.read_text(encoding="utf-8")
        opened = source[source.index("private AgentStream Open("):source.index("internal static AgentStream OpenComposed(")]
        self.assertIn("finally { GC.KeepAlive(this); GC.KeepAlive(over); }", opened)


if __name__ == "__main__":
    unittest.main()
