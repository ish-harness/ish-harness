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

    def test_constructed_errors_are_found_in_every_sdk(self):
        samples = {
            "python": ("wrapper.py", "def f():\n    raise ValueError('owned')\n"),
            "typescript": ("wrapper.ts", "function f() { throw new Error('owned'); }\n"),
            "go": ("wrapper.go", 'package wrapper\nimport "errors"\nfunc f() error { return errors.New("owned") }\n'),
            "csharp": ("Wrapper.cs", 'class Wrapper { void F() => throw new System.Exception("owned"); }\n'),
            "java": ("Wrapper.java", 'class Wrapper { void f() { throw new RuntimeException("owned"); } }\n'),
        }
        with tempfile.TemporaryDirectory(dir=checker.ROOT) as directory:
            for sdk, (name, source_text) in samples.items():
                with self.subTest(sdk=sdk):
                    source = Path(directory) / name
                    source.write_text(source_text)
                    rows = checker.constructed_error_sites(sdk, source)
                    self.assertEqual(len(rows), 1)
                    self.assertIn("owned", rows[0]["snippet"])

    def test_existing_error_rethrows_are_not_construction_sites(self):
        with tempfile.TemporaryDirectory(dir=checker.ROOT) as directory:
            python = Path(directory) / "wrapper.py"
            python.write_text("def f(error):\n    raise error\n")
            java = Path(directory) / "Wrapper.java"
            java.write_text("class Wrapper { void f(RuntimeException error) { throw error; } }\n")
            self.assertEqual(checker.constructed_error_sites("python", python), [])
            self.assertEqual(checker.constructed_error_sites("java", java), [])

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

    def test_module_mutable_state_ignores_java_final_list_of(self):
        with tempfile.TemporaryDirectory() as directory:
            source = Path(directory) / "Wrapper.java"
            source.write_text('class Wrapper { static final java.util.List<String> HANDLER_NAMES = java.util.List.of("x"); }\n')
            self.assertEqual(checker.module_mutable_state_names(source, "java"), [])

    def test_python_snapshot_property_projection_is_a_native_accessor(self):
        source = (
            "class Counters:\n"
            "    @property\n"
            "    def metrics(self):\n"
            "        return self._native.snapshot()\n"
            "    def call_counts(self):\n"
            "        return self.metrics['calls']\n"
        )
        with tempfile.NamedTemporaryFile("w", suffix=".py", dir=checker.ROOT / "sdks/conformance/tests") as module:
            module.write(source)
            module.flush()
            path = str(Path(module.name).relative_to(checker.ROOT))
            item = {"sdk": "python", "public_path": "ish.counters.Counters.call_counts"}
            body = (path, "def call_counts(self):\n    return self.metrics['calls']")
            self.assertTrue(checker.python_accessor_projects_rust_value(item, body))
            self.assertFalse(
                checker.python_accessor_projects_rust_value(
                    item, (body[0], "def call_counts(self):\n    return self.local_cache['calls']")
                )
            )


    def test_generated_native_method_is_a_c_abi_binding_only_when_it_reaches_the_abi(self):
        source = checker.load_source_checker()

        def item(owner, name):
            return {"sdk": "python", "type": owner, "name": name, "module": "ish"}

        # The package no longer re-exports the generated Native* classes (the generated facades are the public
        # API), so none of them is a public binding of the real package.
        self.assertFalse(checker.has_direct_c_abi_binding(item("NativeMemoryStore", "search"), source))
        # Against a package initializer that re-exports them, the generated methods are bindings.
        original_root = checker.ROOT
        with tempfile.TemporaryDirectory() as temp:
            init = Path(temp) / "sdks/python/src/ish/__init__.py"
            init.parent.mkdir(parents=True)
            init.write_text(
                "from . import _ish_core\n"
                "NativeMemoryStore = _ish_core.NativeMemoryStore\n"
                "NativeRunner = _ish_core.NativeRunner\n"
                "NativeSandbox = _ish_core.NativeSandbox\n"
            )
            # Everything except the package initializer is the real repository.
            (Path(temp) / "sdks/c").symlink_to(original_root / "sdks/c")
            (Path(temp) / "crates").symlink_to(original_root / "crates")
            checker.ROOT = Path(temp)
            try:
                # Names its operation through Op in the exact generated method.
                self.assertTrue(checker.has_direct_c_abi_binding(item("NativeMemoryStore", "search"), source))
                # Runs a Rust-exported completion entry point through its generated helper.
                self.assertTrue(checker.has_direct_c_abi_binding(item("NativeRunner", "run_sync"), source))
                # Only returns state its generated constructor stored from sandbox.create.
                self.assertTrue(checker.has_direct_c_abi_binding(item("NativeSandbox", "root_dir"), source))
                # Absent methods and non-generated classes are never bindings.
                self.assertFalse(checker.has_direct_c_abi_binding(item("NativeMemoryStore", "no_such_method"), source))
                self.assertFalse(checker.has_direct_c_abi_binding(item("NativeNotGenerated", "search"), source))
            finally:
                checker.ROOT = original_root

    def test_c_abi_binding_requires_the_generator_banner(self):
        source = checker.load_source_checker()
        original = source.PYTHON_GENERATED_CORE
        source.generated_python_core.cache_clear()
        source.PYTHON_GENERATED_CORE = "sdks/conformance/tests/fixtures/handwritten_ish_core.py"
        try:
            self.assertFalse(checker.has_direct_c_abi_binding(
                {"sdk": "python", "type": "NativeMemoryStore", "name": "search", "module": "ish"}, source
            ))
        finally:
            source.PYTHON_GENERATED_CORE = original
            source.generated_python_core.cache_clear()

if __name__ == "__main__":
    unittest.main()
