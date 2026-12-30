"""Go: a call of Rust that fails is its error, never a value of the SDK's own.

The calls cannot be made to fail from a test once the library is loaded, so the generated SDK's template is read."""

import unittest
from pathlib import Path

CORE = Path(__file__).resolve().parents[2] / "generator" / "emit" / "go" / "core.go.txt"


class FailedCallTests(unittest.TestCase):
    def test_a_failed_status_call_is_not_a_refusal(self):
        source = CORE.read_text(encoding="utf-8")
        accepted = source[source.index("func hostAccepted("):source.index("// refusedStatus")]
        self.assertIn("return answer.Accepted, err", accepted)
        self.assertNotIn("reported(", accepted)


if __name__ == "__main__":
    unittest.main()
