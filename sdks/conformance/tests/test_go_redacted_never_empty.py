"""Go: the debug text of a secret member is Rust's placeholder when Rust cannot be asked, never the empty text.

The call cannot be made to fail once the library is loaded, so the generated SDK's template is read."""

import unittest
from pathlib import Path

CORE = Path(__file__).resolve().parents[2] / "generator" / "emit" / "go" / "core.go.txt"


class RedactedTests(unittest.TestCase):
    def test_the_answer_starts_as_the_placeholder(self):
        source = CORE.read_text(encoding="utf-8")
        redacted = source[source.index("func Redacted["):][:700]
        self.assertIn('{"%%REDACTED%%"}', redacted)


if __name__ == "__main__":
    unittest.main()
