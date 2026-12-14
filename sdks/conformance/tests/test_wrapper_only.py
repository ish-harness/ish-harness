"""The uniform wrapper-only gate: one implementation, the same rules for Python, TypeScript, Go, C# and Java."""

import importlib.util
import json
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "check_wrapper_only.py"
SPEC = importlib.util.spec_from_file_location("check_wrapper_only", SCRIPT)
checker = importlib.util.module_from_spec(SPEC)
assert SPEC and SPEC.loader
sys.modules[SPEC.name] = checker
SPEC.loader.exec_module(checker)


def branches(sdk: str, suffix: str, source: str) -> dict:
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / f"x{suffix}"
        path.write_text(source, encoding="utf-8")
        rows, _ = checker.callables_of(sdk, path)
        return {row["symbol"]: row["branches"] for row in rows}


class BranchCountTests(unittest.TestCase):
    def test_short_circuit_operators_and_switch_cases_count_in_every_language(self):
        self.assertEqual(branches("typescript", ".ts", "function f(a, b, c) { return a && b || c ?? 1; }")["f"], 3)
        self.assertEqual(branches("python", ".py", "def f(a, b, c):\n    return a and b or c\n")["f"], 2)
        self.assertEqual(branches("csharp", ".cs", "class C { int F(int? a, bool b, bool c) { return (a ?? 1) + (b && c ? 1 : 0); } }")["C.F"], 3)
        self.assertEqual(branches("java", ".java", "class C { boolean f(boolean a, boolean b) { return a && b || a; } }")["C.f"], 2)
        self.assertGreaterEqual(branches("typescript", ".ts", "function f(x) { switch (x) { case 1: return 1; case 2: return 2; default: return 3; } }")["f"], 3)
        self.assertGreaterEqual(branches("go", ".go", "package p\nfunc f(x int) int { switch x { case 1: return 1; case 2: return 2 }; return 0 }")["f"], 2)

    def test_rust_is_the_sixth_sdk_with_the_same_rules(self):
        src = "pub fn a(x: i32, y: bool) -> i32 { if x > 0 && y { return 1; } for i in 0..3 { if i == 1 || y {} } match x { 1 => 1, _ => 3 } }"
        self.assertEqual(branches("rust", ".rs", src)["a"], 7)

    def test_guards_count_there_is_no_guard_exemption(self):
        go = "package p\nfunc f(a, b, c error) error {\n if a != nil { return a }\n if b != nil { return b }\n if c != nil { return c }\n if a == b { return nil }\n return nil\n}\n"
        self.assertEqual(branches("go", ".go", go)["f"], 4)
        java = "class C { void f(Object a, Object b) { if (a == null) return; if (b == null) return; if (a == b) return; if (b != a) return; } }"
        self.assertEqual(branches("java", ".java", java)["C.f"], 4)

    def test_typescript_private_and_anonymous_callables_are_scanned(self):
        source = ("class K { #hidden(a: number) { if (a) { if (a > 1) { if (a > 2) { if (a > 3) { return 1; } } } } return 0; }\n"
                  "  private composeRequest(a: number) { return a ? (a > 1 ? (a > 2 ? (a > 3 ? 1 : 2) : 3) : 4) : 5; } }\n"
                  "const cb = (a: number) => { if (a) { if (a > 1) { if (a > 2) { if (a > 3) { return 1; } } } } };\n")
        rows = branches("typescript", ".ts", source)
        self.assertGreater(rows["K.composeRequest"], checker.MAX_BRANCHES)
        self.assertGreater(rows["K.#hidden"], checker.MAX_BRANCHES)
        self.assertGreater(rows["cb"], checker.MAX_BRANCHES)

    def test_nested_callables_are_counted_on_their_own(self):
        rows = branches("python", ".py", "def outer(a):\n    def inner(b):\n        if b:\n            if b > 1:\n                return 1\n    return inner\n")
        self.assertEqual(rows["outer"], 0)
        self.assertEqual(rows["outer.inner"], 2)


class FindingTests(unittest.TestCase):
    def test_sdk_worded_errors_are_found_but_rust_envelope_errors_are_not(self):
        with tempfile.TemporaryDirectory() as directory:
            go = Path(directory) / "x.go"
            go.write_text('package p\nimport "errors"\nfunc f() error { return errors.New("closed by the SDK") }\n'
                          'func g(env E) error { return NewIshError(env.Message) }\n', encoding="utf-8")
            sites = checker.error_sites("go", go)
            self.assertEqual([s['line'] for s in sites], [3])  # errors.New is the SDK's own; NewIshError(env.Message) is Rust's envelope
            py = Path(directory) / "x.py"
            py.write_text("def f():\n    raise ValueError('mine')\ndef g():\n    raise asyncio.CancelledError()\nassert 1\n", encoding="utf-8")
            self.assertEqual(len(checker.error_sites("python", py)), 2)  # the raise and the assert; cancellation is the primitive's own
            cs = Path(directory) / "x.cs"
            cs.write_text("class C { void F(object a) { ArgumentNullException.ThrowIfNull(a); throw new IshException(\"mine\"); } }", encoding="utf-8")
            self.assertEqual(len(checker.error_sites("csharp", cs)), 2)

    def test_module_state_is_found_when_written_and_lookup_tables_are_not(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "m.py").write_text("_cache = {}\nTABLE = {'a': 1}\ndef put(k, v):\n    _cache[k] = v\n", encoding="utf-8")
            text = (root / "m.py").read_text()
            hits = [m.group("name") for m in checker.MUTABLE_STATE["python"].finditer(text)]
            self.assertEqual(hits, ["_cache"])


class AllowlistTests(unittest.TestCase):
    def base(self, **entry):
        row = {"sdk": "python", "file": "sdks/python/src/ish/_kernel.py", "symbol": "unwrap", "category": "abi-marshal",
               "reason": "decodes the envelope", "max_branches": 6}
        row.update(entry)
        callables = [{"sdk": "python", "file": "sdks/python/src/ish/_kernel.py", "symbol": "unwrap", "line": 1, "branches": 6}]
        return {"categories": list(checker.PLUMBING_CATEGORIES), "entries": [row]}, callables

    def test_a_valid_entry_is_accepted(self):
        doc, callables = self.base()
        self.assertEqual(checker.check_allowlist(doc, callables)[0], [])

    def test_entries_must_name_a_real_symbol_a_plumbing_file_and_a_category(self):
        for override, needle in (({"symbol": "nope"}, "no such callable"), ({"category": "behaviour"}, "category"),
                                 ({"file": "sdks/python/src/ish/client.py"}, "does not exist|only the kernel"),
                                 ({"max_branches": 5}, "exceed the pinned"), ({"reason": ""}, "no reason")):
            doc, callables = self.base(**override)
            problems = " ".join(checker.check_allowlist(doc, callables)[0])
            self.assertRegex(problems, needle, override)

    def test_an_entry_for_a_callable_within_budget_is_stale(self):
        doc, callables = self.base()
        callables[0]["branches"] = 2
        self.assertIn("stale", " ".join(checker.check_allowlist(doc, callables)[0]))

    def test_the_committed_allowlist_has_only_live_plumbing_entries(self):
        result = checker.scan()
        problems, _ = checker.check_allowlist(checker.load_allowlist(), result["callables"])
        self.assertEqual(problems, [])


if __name__ == "__main__":
    unittest.main()
