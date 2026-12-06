import importlib.util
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


class WrapperOnlyRuleTests(unittest.TestCase):
    def test_null_and_optional_marshal_guards_do_not_count_as_policy(self):
        body = '''
        {
          if (options.value != null) args.put("value", options.value);
          if (response.TryGetProperty("x", out var value)) args["x"] = value;
          return client.invoke("agent.run", args);
        }
        '''
        self.assertLessEqual(checker.tree_sitter_branch_count("csharp", body), 3)

    def test_substantive_routing_and_loops_exceed_budget(self):
        body = '''
        {
          if (mode == "ask") first();
          if (mode == "readonly") second();
          if (mode == "auto") third();
          while (pending) process();
        }
        '''
        self.assertGreater(checker.tree_sitter_branch_count("typescript", body), 3)

    def test_python_branch_budget_uses_python_ast(self):
        tree = __import__("ast").parse("def f(value):\n    if value is None:\n        return 0\n    if value == 2:\n        return 1\n")
        self.assertEqual(checker.python_ast_branch_count(tree), 1)

    def test_allowlist_categories_are_restricted(self):
        document = {
            "categories": {
                "ffi_lifecycle": "ffi", "async_callback": "callback",
                "http_server": "http", "storage_connector": "storage",
            },
            "contracts": [],
        }
        self.assertEqual(checker.allowed_contracts(document), {})
        document["categories"]["business_logic"] = "not permitted"
        with self.assertRaises(ValueError):
            checker.allowed_contracts(document)

    def test_comments_do_not_trigger_forbidden_primitive_scan(self):
        source = "# time.sleep(1)\nvalue = client.invoke('agent.run', {})\n"
        cleaned = checker.strip_comments_and_literals(source, "python")
        self.assertIsNone(checker.FORBIDDEN_PATTERNS[0][1].search(cleaned))

    def test_timer_is_detected_in_executable_source(self):
        source = "asyncio.sleep(delay)\n"
        self.assertTrue(checker.FORBIDDEN_PATTERNS[0][1].search(source))

    def test_module_mutable_state_finds_python_cache(self):
        with tempfile.TemporaryDirectory() as directory:
            source = Path(directory) / "module.py"
            source.write_text("request_cache = {}\n")
            self.assertEqual(checker.module_mutable_state_names(source, "python"), ["request_cache"])

    def test_module_mutable_state_finds_typescript_weak_map(self):
        with tempfile.TemporaryDirectory() as directory:
            source = Path(directory) / "module.ts"
            source.write_text("const clientHandles = new WeakMap<object, string>();\n")
            self.assertEqual(checker.module_mutable_state_names(source, "typescript"), ["clientHandles"])


if __name__ == "__main__":
    unittest.main()
