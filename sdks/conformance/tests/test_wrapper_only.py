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

    def test_typescript_private_arrow_callbacks_are_scanned(self):
        with tempfile.TemporaryDirectory() as directory:
            source = Path(directory) / "wrapper.ts"
            source.write_text(
                "const helper = (value: number) => {\n"
                "  if (value > 0) one();\n"
                "  if (value > 1) two();\n"
                "  if (value > 2) three();\n"
                "  if (value > 3) four();\n"
                "};\n"
            )
            rows = checker.tree_sitter_private_callable_branches("typescript", source)
            self.assertTrue(any(name == "helper" and branches > 3 for name, _, branches in rows))

    def test_go_function_literals_are_scanned(self):
        with tempfile.TemporaryDirectory() as directory:
            source = Path(directory) / "wrapper.go"
            source.write_text(
                "package wrapper\n"
                "var helper = func(value int) {\n"
                "  if value > 0 { one() }\n"
                "  if value > 1 { two() }\n"
                "  if value > 2 { three() }\n"
                "  if value > 3 { four() }\n"
                "}\n"
            )
            rows = checker.tree_sitter_private_callable_branches("go", source)
            self.assertTrue(any(name.startswith("anonymous_function_at_") and branches > 3 for name, _, branches in rows))

    def test_java_and_csharp_lambdas_are_scanned(self):
        samples = {
            "java": "class Wrapper { Runnable helper = () -> { if (a()) b(); if (c()) d(); if (e()) f(); if (g()) h(); }; }",
            "csharp": "class Wrapper { Action helper = () => { if (A()) B(); if (C()) D(); if (E()) F(); if (G()) H(); }; }",
        }
        with tempfile.TemporaryDirectory() as directory:
            for sdk, text in samples.items():
                with self.subTest(sdk=sdk):
                    source = Path(directory) / ("Wrapper.java" if sdk == "java" else "Wrapper.cs")
                    source.write_text(text)
                    rows = checker.tree_sitter_private_callable_branches(sdk, source)
                    self.assertTrue(any(name.startswith("anonymous_function_at_") and branches > 3 for name, _, branches in rows))

    def test_python_branch_budget_uses_python_ast(self):
        tree = __import__("ast").parse("def f(value):\n    if value is None:\n        return 0\n    if value == 2:\n        return 1\n")
        self.assertEqual(checker.python_ast_branch_count(tree), 1)

    def test_python_branch_budget_counts_exceptions_and_comprehension_filters(self):
        tree = __import__("ast").parse(
            "def f(values):\n"
            "    try:\n"
            "        return [value for value in values if value]\n"
            "    except ValueError:\n"
            "        return []\n"
        )
        self.assertEqual(checker.python_ast_branch_count(tree), 3)

    def test_python_nested_callback_branches_are_counted_on_callback_only(self):
        source = (
            "def outer(value):\n"
            "    if value > 0:\n"
            "        return None\n"
            "    def callback(item):\n"
            "        if item > 0: one()\n"
            "        if item > 1: two()\n"
            "        if item > 2: three()\n"
            "        if item > 3: four()\n"
            "    return callback(value)\n"
        )
        tree = __import__("ast").parse(source)
        self.assertEqual(checker.python_ast_branch_count(tree), 1)
        rows = checker.python_private_callable_branches(source)
        self.assertIn(("outer.callback", 4, 4), rows)

    def test_typescript_nested_callback_branches_are_counted_on_callback_only(self):
        body = """{
          if (value > 0) return;
          const callback = (item: number) => {
            if (item > 0) one();
            if (item > 1) two();
            if (item > 2) three();
            if (item > 3) four();
          };
          callback(value);
        }"""
        self.assertEqual(checker.tree_sitter_branch_count("typescript", body), 1)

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

    def test_checker_evasion_patterns_are_rejected(self):
        samples = (
            "(_ for _ in ()).throw(ValueError())",
            "_tc(callback)",
            "_w(callback)",
            "[items.append(value) for value in values]",
            "condition and setattr(target, 'value', value)",
            "hidden = lambda value: items.append(value)",
            "self.output_payload(setattr(self, 'output_payload', val), None)[-1]",
        )
        for source in samples:
            with self.subTest(source=source):
                self.assertTrue(
                    any(pattern.search(source) for _, pattern in checker.FORBIDDEN_PATTERNS),
                    source,
                )

    def test_allowlist_branch_budget_has_a_hard_ceiling(self):
        document = {
            "categories": {
                "ffi_lifecycle": "ffi", "async_callback": "callback",
                "http_server": "http", "storage_connector": "storage",
            },
            "contracts": [],
            "symbols": [{"sdk": "python", "public_path": "example", "branch_budget": 7}],
        }
        with self.assertRaises(ValueError):
            checker.allowed_contracts(document)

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

    def test_python_snapshot_property_projection_is_a_native_accessor(self):
        item = {
            "sdk": "python",
            "public_path": "ish.primitives.interceptors.MetricsInterceptor.call_counts",
        }
        body = (
            "sdks/python/src/ish/primitives/interceptors.py",
            "def call_counts(self):\n    return self.metrics['calls']",
        )
        self.assertTrue(checker.python_accessor_projects_rust_value(item, body))
        self.assertFalse(
            checker.python_accessor_projects_rust_value(
                item, (body[0], "def call_counts(self):\n    return self.local_cache['calls']")
            )
        )


if __name__ == "__main__":
    unittest.main()
