"""A call of Rust that fails is never answered with the SDK's zero value, and debug text of a secret is never empty.

A call of the library cannot be made to fail from a test, so the generated SDKs' templates are read."""

import unittest
from pathlib import Path

EMIT = Path(__file__).resolve().parents[2] / "generator" / "emit"


def template(path: str) -> str:
    return (EMIT / path).read_text(encoding="utf-8")


class FailedCallTests(unittest.TestCase):
    def test_go_hands_back_the_error_or_reports_it_and_decides_nothing_from_a_zero_value(self):
        source = template("go/core.go.txt")
        self.assertIn("func reported[T any](_ T, err error) { Report(err) }", source)
        self.assertNotIn("id = c.parent", source)  # the token of its own, never the parent's in its place
        self.assertIn("func (c *Cancellation) Cancel() error", source)
        self.assertIn("func (c *Cancellation) OnCancel(fn func()) (func() error, error)", source)
        self.assertIn("func (c *HandleCell) IsClosed() (bool, error)", source)
        self.assertIn("func (c *HandleCell) CloseAnswer() (json.RawMessage, error)", source)
        self.assertIn("if unread != nil { return unread }", source)
        self.assertIn("token, err := cancellation.nativeID(); if err != nil { s.release(); return err }", source)

    def test_debug_text_of_a_secret_is_the_placeholder_when_rust_cannot_be_asked(self):
        self.assertIn("return %%placeholder%%; }", template("csharp/Core.cs"))
        self.assertIn("return PLACEHOLDER; }", template("java/Wire.java"))
        self.assertIn("%%REDACTED%%", template("go/core.go.txt"))
        self.assertIn('Object("@@REDACTED@@")', template("typescript/runtime.ts"))
        self.assertIn("return _ops.DEBUG_PLACEHOLDER", template("python_types.py"))
        self.assertIn("f.write_str(ish_core::ffi::debug_placeholder())", template("rust/runtime.rs"))


if __name__ == "__main__":
    unittest.main()
