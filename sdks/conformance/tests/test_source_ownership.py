import importlib.util
import json
import sys
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "check_source_ownership.py"
SPEC = importlib.util.spec_from_file_location("check_source_ownership", SCRIPT)
checker = importlib.util.module_from_spec(SPEC)
assert SPEC and SPEC.loader
sys.modules[SPEC.name] = checker
SPEC.loader.exec_module(checker)


class SourceOwnershipCallPathTests(unittest.TestCase):
    def setUp(self):
        self.item = {
            "id": "decl-1",
            "sdk": "python",
            "kind": "method",
            "public_path": "ish.Agent.run",
            "mapping": {"classification": "portable", "rust_capability": "agent.run"},
        }
        self.inventory = {"api_items": [self.item]}
        self.record = {
            "id": "decl-1",
            "sdk": "python",
            "public_path": "ish.Agent.run",
            "sdk_sources": ["sdks/python/src/ish/agent.py"],
            "bridge_source": "sdks/python/src/ish/abi.py",
            "rust_capability": "agent.run",
            "rust_sources": ["crates/ish-core/src/ffi/agent.rs"],
            "call_evidence": {
                "kind": "python_source_audit",
                "evidence": {
                    "kind": "direct_pyo3_binding",
                    "source": "sdks/python/src/ish/abi.py",
                    "symbol": "_ish_core.ish_invoke_json_py",
                },
            },
        }

    def test_complete_record_matches_declaration(self):
        source_path = "sdks/conformance/tests/fixtures/source_ownership_python.py"
        item = dict(self.item, type="DirectTarget", name="run", public_path="ish.DirectTarget.run")
        inventory = {"api_items": [item]}
        record = dict(self.record, public_path=item["public_path"], sdk_sources=[source_path])
        record["call_evidence"] = {
            "kind": "python_source_audit",
            "evidence": {
                "kind": "direct_pyo3_binding",
                "source": source_path,
                "symbol": "_ish_core.ish_invoke_json_py",
                "path": [item["public_path"]],
                "core_calls": ["ish_core::ffi::ish_invoke_json"],
            },
        }
        self.assertEqual(
            checker.check_call_path_records(
                inventory, [record], {"agent.run"}, set()
            ),
            [],
        )

    def test_missing_record_fails(self):
        errors = checker.check_call_path_records(
            self.inventory, [], {"agent.run"}, set()
        )
        self.assertTrue(any("missing call-path record" in error for error in errors))

    def test_mismatched_capability_fails(self):
        record = dict(self.record, rust_capability="agent.stream")
        errors = checker.check_call_path_records(
            self.inventory, [record], {"agent.run"}, set()
        )
        self.assertTrue(any("capability is missing, changed, or unknown" in error for error in errors))

    def test_csharp_java_records_require_operation_call_evidence(self):
        item = dict(self.item, sdk="java", public_path="io.github.ishharness.Agent.run", name="run")
        item["mapping"] = {"classification": "portable", "rust_capability": "agent.run"}
        inventory = {"api_items": [item]}
        record = dict(self.record, sdk="java", public_path=item["public_path"])
        record["call_evidence"] = {
            "kind": "direct_operation", "operation": "agent.run",
            "source": "sdks/java/src/main/java/io/github/ishharness/Agent.java", "symbol": "run",
        }
        errors = checker.check_call_path_records(inventory, [record], {"agent.run"}, set())
        self.assertTrue(any("lacks a unique exact declaration match" in error for error in errors))

    def test_multi_operation_adapter_requires_each_rust_call_edge(self):
        import copy
        inventory_path = checker.ROOT / "sdks/conformance/public-api-surface.json"
        records_path = checker.ROOT / "sdks/conformance/source-ownership-map.json"
        manifest_path = checker.ROOT / "sdks/c/abi/operations.json"
        items = json.loads(inventory_path.read_text())["api_items"]
        item = next(row for row in items if row.get("public_path") == "Ish.Harness.AsyncDelegationFleet.Cancel")
        record = next(row for row in json.loads(records_path.read_text())["call_paths"] if row.get("id") == item["id"])
        record = copy.deepcopy(record)
        record["call_evidence"]["steps"][0]["call_arity"] = 999
        operations = set(json.loads(manifest_path.read_text())["operations"])
        errors = checker.check_call_path_records({"api_items": [item]}, [record], operations, set())
        self.assertTrue(any("multi-operation adapter step" in error for error in errors), errors)

    def test_go_excerpt_from_unrelated_same_file_function_is_rejected(self):
        inventory_path = checker.ROOT / "sdks/conformance/public-api-surface.json"
        records_path = checker.ROOT / "sdks/conformance/source-ownership-map.json"
        manifest_path = checker.ROOT / "sdks/c/abi/operations.json"
        inventory = __import__("json").loads(inventory_path.read_text())
        records = __import__("json").loads(records_path.read_text())["call_paths"]
        item = next(row for row in inventory["api_items"] if row.get("public_path") == "ish.AcceptsSecretPath")
        record = next(row for row in records if row.get("id") == item["id"])
        record = __import__("copy").deepcopy(record)
        evidence = record["call_evidence"]["method_body_evidence"][0]
        source = checker.source_text(checker.ROOT / evidence["source"])
        unrelated = checker.named_brace_body(source, "func CaptureEnvironmentFingerprint(client *IshClient, baseDir string, maxFiles *int64) (EnvironmentFingerprint, error)")
        self.assertIsNotNone(unrelated)
        self.assertNotEqual(evidence["signature"], "func CaptureEnvironmentFingerprint(client *IshClient, baseDir string, maxFiles *int64) (EnvironmentFingerprint, error)")
        evidence["body_excerpt"] = unrelated
        evidence["body_sha256"] = "claimed-operation-metadata-remains-unchanged"
        operations = set(__import__("json").loads(manifest_path.read_text())["operations"])
        errors = checker.check_call_path_records(inventory, [record], operations, set())
        self.assertTrue(any("not the body of its named callable" in error for error in errors), errors)

    def test_python_direct_operation_must_be_in_named_callable_body(self):
        source_path = "sdks/conformance/tests/fixtures/source_ownership_python.py"
        source = (checker.ROOT / source_path).read_text()
        item = dict(self.item, type="Target", name="read")
        item["mapping"] = {"classification": "portable", "rust_capability": "agent.run"}
        inventory = {"api_items": [item]}
        record = dict(self.record, public_path=item["public_path"])
        record["call_evidence"] = {
            "kind": "python_source_audit",
            "evidence": {
                "kind": "direct_abi_operation",
                "operation": "agent.run",
                "symbol": "read",
                "source": source_path,
                "line": next(index for index, value in enumerate(source.splitlines(), 1) if "client.invoke" in value),
            },
        }
        errors = checker.check_call_path_records(inventory, [record], {"agent.run"}, set())
        self.assertTrue(any("absent from its named callable body" in error for error in errors), errors)

    def test_python_named_delegate_reaches_operation(self):
        source = """
class Target:
    def run(self):
        return self._invoke()

    def _invoke(self):
        return client.invoke(\"agent.run\")

class Other:
    def _invoke(self):
        return client.invoke(\"agent.stream\")
    def _missing(self):
        return client.invoke(\"agent.run\")
"""
        self.assertTrue(
            checker.python_operation_reachable(source, "run", "Target", "agent.run")
        )
        self.assertFalse(
            checker.python_operation_reachable(source, "run", "Target", "agent.stream")
        )
        unrelated_receiver = source.replace("return self._invoke()", "return self._missing()")
        self.assertFalse(
            checker.python_operation_reachable(
                unrelated_receiver, "run", "Target", "agent.run"
            )
        )

    def test_python_helper_call_edge_is_checked_in_the_declaring_body(self):
        self.assertTrue(checker.python_callable_invokes(
            "def public(): return self._helper()", "_helper"
        ))
        self.assertFalse(checker.python_callable_invokes(
            "def public(): return self._other()", "_helper"
        ))

    def test_pyo3_class_method_evidence_checks_python_to_rust_path(self):
        inventory = json.loads(
            (checker.ROOT / "sdks/conformance/public-api-surface.json").read_text()
        )
        paths = json.loads(
            (checker.ROOT / "sdks/conformance/source-ownership-map.json").read_text()
        )["call_paths"]
        item = next(
            row for row in inventory["api_items"]
            if row.get("public_path") == "ish.primitives.interceptors.Metrics.record_call"
        )
        record = next(row for row in paths if row.get("id") == item["id"])
        operations = set(
            json.loads((checker.ROOT / "sdks/c/abi/operations.json").read_text())["operations"]
        )
        features = {"observability.metrics-accumulator"}
        self.assertEqual(
            checker.check_call_path_records({"api_items": [item]}, [record], operations, features),
            [],
        )
        import copy
        invalid = copy.deepcopy(record)
        invalid["call_evidence"]["evidence"]["python_symbol"] = "record_error"
        errors = checker.check_call_path_records(
            {"api_items": [item]}, [invalid], operations, features
        )
        self.assertTrue(any("does not call the recorded PyO3 method" in error for error in errors), errors)

    def test_direct_pyo3_class_method_evidence_checks_export_and_core_call(self):
        import copy

        inventory = json.loads(
            (checker.ROOT / "sdks/conformance/public-api-surface.json").read_text()
        )
        paths = json.loads(
            (checker.ROOT / "sdks/conformance/source-ownership-map.json").read_text()
        )["call_paths"]
        item = next(
            row for row in inventory["api_items"]
            if row.get("public_path") == "ish.NativeBm25Index.add_document"
        )
        record = next(row for row in paths if row.get("id") == item["id"])
        operations = set(
            json.loads((checker.ROOT / "sdks/c/abi/operations.json").read_text())["operations"]
        )
        features = {"context.bm25-portable-index"}
        self.assertEqual(
            checker.check_call_path_records({"api_items": [item]}, [record], operations, features),
            [],
        )
        invalid = copy.deepcopy(record)
        invalid["call_evidence"]["evidence"]["binding"]["core_calls"] = ["inner.search"]
        errors = checker.check_call_path_records(
            {"api_items": [item]}, [invalid], operations, features
        )
        self.assertTrue(any("Rust core call 'inner.search' is absent" in error for error in errors), errors)

    def test_rust_free_function_extractor_is_function_scoped(self):
        source = """
#[pyfunction]
pub fn outer<'py>(py: Python<'py>) -> PyResult<()> {
    inner()?;
    Ok(())
}
pub fn inner() -> Result<(), Error> { Ok(()) }
"""
        body = checker.rust_free_function_body(source, "outer")
        self.assertIsNotNone(body)
        self.assertIn("inner()?", body)
        self.assertNotIn("Ok(()) }", body)

    def test_go_ts_named_delegate_reaches_operation(self):
        original = checker.go_ts_callable_index
        checker.go_ts_callable_index = lambda _sdk: {
            "invoke": [("{ return client.invoke(\"agent.run\") }", "Client", "sdks/typescript/src/index.ts")]
        }
        try:
            path = checker.trace_go_ts_operation(
                "typescript", "{ return this.invoke() }", "Client",
                "sdks/typescript/src/index.ts", "run", "agent.run",
            )
            self.assertEqual(path, [
                {"source": "sdks/typescript/src/index.ts", "symbol": "run"},
                {"source": "sdks/typescript/src/index.ts", "symbol": "invoke"},
            ])
            self.assertIsNone(checker.trace_go_ts_operation(
                "typescript", "{ return this.invoke() }", "Client",
                "sdks/typescript/src/index.ts", "run", "agent.stream",
            ))
        finally:
            checker.go_ts_callable_index = original

    def test_typescript_method_evidence_is_bound_to_declaring_class(self):
        source_path = "sdks/conformance/tests/fixtures/source_ownership_typescript.ts"
        source = (checker.ROOT / source_path).read_text()
        item = dict(
            self.item,
            sdk="typescript",
            kind="MethodDeclaration",
            type="Target",
            name="run",
            public_path="ish.Target.run",
        )
        item["mapping"] = {"classification": "portable", "rust_capability": "agent.run"}
        inventory = {"api_items": [item]}
        record = dict(self.record, sdk="typescript", public_path=item["public_path"])
        record["call_evidence"] = {
            "kind": "go_ts_source_audit",
            "evidence": {
                "kind": "direct_operation_call",
                "actual_operations": ["agent.run"],
                "mapping_assessment": "matches_actual_operation",
            },
            "method_body_evidence": [{
                "source": source_path,
                "signature": "run(): string",
                "body_excerpt": "{ return client.invoke(\"agent.run\"); }",
            }],
            "rust_dispatch_sources": {},
        }
        errors = checker.check_call_path_records(inventory, [record], {"agent.run"}, set())
        self.assertTrue(any("not the body of its named callable" in error for error in errors), errors)
        current_body = next(
            body
            for _header, body, owner in checker.typescript_callable_bodies(
                str((checker.ROOT / source_path).resolve())
            )["run"]
            if owner == "Target"
        )
        record["call_evidence"]["method_body_evidence"][0]["body_excerpt"] = current_body
        errors = checker.check_call_path_records(inventory, [record], {"agent.run"}, set())
        self.assertTrue(
            any("not called in the current SDK callable body" in error for error in errors),
            errors,
        )

    def test_method_scanner_finds_direct_operation_call(self):
        path = checker.ROOT / "sdks/java/src/main/java/io/github/ishharness/EvaluationClient.java"
        bodies = checker.method_bodies(path, "caseId")
        self.assertTrue(any('"eval.case_id"' in body for body in bodies))

    def test_constructor_initializer_is_available_for_delegate_evidence(self):
        path = checker.ROOT / "sdks/csharp/Security.cs"
        declarations = checker.method_declarations(path, "DataPlanePolicy")
        public = next(item for item in declarations if len(item["parameters"]) == 7)
        self.assertIn(": this(", public["body"])

    def test_nested_java_overloads_are_distinguished_by_declaring_type(self):
        path = checker.ROOT / "sdks/java/src/main/java/io/github/ishharness/DataTables.java"
        declarations = checker.method_declarations(path, "get")
        blob_get = next(item for item in declarations if item.get("owner") == "BlobTable")
        self.assertIn('"data.blob.get"', blob_get["body"])
        self.assertTrue(any(item.get("owner") == "ObjectTable" for item in declarations))

    def test_rust_impl_method_extractor_is_method_scoped(self):
        path = checker.ROOT / "crates/ish-py/src/memory_bindings.rs"
        source = path.read_text()
        body = checker.rust_impl_method_body(source, "PyAgentsMdMemory", "append")
        self.assertIsNotNone(body)
        self.assertIn("self.inner.append", body)
        self.assertIsNone(checker.rust_impl_method_body(source, "PyAgentsMdMemory", "missing"))

    def test_python_pyo3_record_requires_core_call_in_exact_method_body(self):
        item = dict(self.item, public_path="ish.NativeAgentsMdMemory.append", type="NativeAgentsMdMemory", name="append")
        inventory = {"api_items": [item]}
        record = {
            "id": "decl-1",
            "sdk": "python",
            "public_path": item["public_path"],
            "sdk_sources": ["sdks/python/src/ish/__init__.py"],
            "bridge_source": "sdks/python/src/ish/abi.py",
            "rust_capability": "agent.run",
            "rust_sources": ["crates/ish-core/src/ffi.rs"],
            "call_evidence": {
                "kind": "python_source_audit",
                "evidence": {
                    "kind": "pyo3_to_rust_method",
                    "source": "sdks/python/src/ish/__init__.py",
                    "symbol": "NativeAgentsMdMemory.append",
                    "binding": {
                        "source": "crates/ish-py/src/memory_bindings.rs",
                        "symbol": "PyAgentsMdMemory::append",
                        "core_calls": ["self.inner.this_call_does_not_exist"],
                    },
                },
            },
        }
        errors = checker.check_call_path_records(inventory, [record], {"agent.run"}, set())
        self.assertTrue(any("absent from PyAgentsMdMemory::append body" in error for error in errors), errors)


if __name__ == "__main__":
    unittest.main()
