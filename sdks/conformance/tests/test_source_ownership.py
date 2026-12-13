import importlib.util
import json
import sys
import tempfile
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
                    "kind": "python_c_abi_function",
                    "source": "sdks/python/src/ish/abi.py",
                    "symbol": "abi_invoke",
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
            "evidence": self.generic_invoke_evidence(source_path, item["public_path"]),
        }
        self.assertEqual(
            checker.check_call_path_records(
                inventory, [record], {"agent.run"}, set()
            ),
            [],
        )

    @staticmethod
    def generic_invoke_evidence(source_path, public_path):
        return {
            "kind": "python_c_abi_function",
            "source": source_path,
            "symbol": "run",
            "path": [public_path],
            "native_call": "_ish_core.ish_invoke_json_py",
            "caller_operations": ["agent.run"],
            "binding": {
                "source": checker.PYTHON_GENERATED_CORE,
                "symbol": "ish_invoke_json_py",
                "generic_operation": True,
            },
        }

    def direct_target(self):
        source_path = "sdks/conformance/tests/fixtures/source_ownership_python.py"
        item = dict(self.item, type="DirectTarget", name="run", public_path="ish.DirectTarget.run")
        record = dict(self.record, public_path=item["public_path"], sdk_sources=[source_path])
        record["call_evidence"] = {
            "kind": "python_source_audit",
            "evidence": self.generic_invoke_evidence(source_path, item["public_path"]),
        }
        return item, record

    def test_c_abi_function_requires_the_caller_operation_constant(self):
        import copy

        item, record = self.direct_target()
        invalid = copy.deepcopy(record)
        invalid["call_evidence"]["evidence"]["caller_operations"] = ["agent.options.validate"]
        errors = checker.check_call_path_records(
            {"api_items": [item]}, [invalid], {"agent.run", "agent.options.validate"}, set()
        )
        self.assertTrue(any("does not pass Op.AgentOptionsValidate" in error for error in errors), errors)

    def test_c_abi_function_requires_the_exact_native_call(self):
        import copy

        item, record = self.direct_target()
        invalid = copy.deepcopy(record)
        invalid["call_evidence"]["evidence"]["binding"] = {
            "source": checker.PYTHON_GENERATED_CORE,
            "symbol": "context_read_file_py",
            "operations": ["context.file.read"],
        }
        invalid["call_evidence"]["evidence"]["native_call"] = "_ish_core.context_read_file_py"
        invalid["call_evidence"]["evidence"].pop("caller_operations")
        errors = checker.check_call_path_records({"api_items": [item]}, [invalid], {"agent.run", "context.file.read"}, set())
        self.assertTrue(any("does not call _ish_core.context_read_file_py" in error for error in errors), errors)

    def test_hand_written_core_module_cannot_satisfy_binding_evidence(self):
        fixture = "sdks/conformance/tests/fixtures/handwritten_ish_core.py"
        item, record = self.direct_target()
        record["call_evidence"]["evidence"]["binding"]["source"] = fixture
        original = checker.PYTHON_GENERATED_CORE
        checker.generated_python_core.cache_clear()
        checker.PYTHON_GENERATED_CORE = fixture
        try:
            errors = checker.check_call_path_records({"api_items": [item]}, [record], {"agent.run"}, set())
        finally:
            checker.PYTHON_GENERATED_CORE = original
            checker.generated_python_core.cache_clear()
        self.assertTrue(any("lacks its generator banner" in error for error in errors), errors)
        # Evidence pointing at any module other than the generated one is refused outright.
        errors = checker.check_call_path_records({"api_items": [item]}, [record], {"agent.run"}, set())
        self.assertTrue(any("must be the generated" in error for error in errors), errors)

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
        item = dict(self.item, sdk="java", public_path="io.github.ishharness.DurableWorkflow.runHostStep", name="runHostStep")
        item["mapping"] = {"classification": "portable", "rust_capability": "agent.run"}
        inventory = {"api_items": [item]}
        record = dict(self.record, sdk="java", public_path=item["public_path"])
        record["call_evidence"] = {
            "kind": "direct_operation", "operation": "agent.run",
            "source": "sdks/conformance/tests/fixtures/SourceOwnershipFixture.java", "symbol": "runHostStep",
        }
        errors = checker.check_call_path_records(inventory, [record], {"agent.run"}, set())
        self.assertTrue(any("lacks a unique exact declaration match" in error for error in errors))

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

    @staticmethod
    def real_record(public_path):
        inventory = json.loads(
            (checker.ROOT / "sdks/conformance/public-api-surface.json").read_text()
        )
        paths = json.loads(
            (checker.ROOT / "sdks/conformance/source-ownership-map.json").read_text()
        )["call_paths"]
        item = next(
            row for row in inventory["api_items"]
            if row.get("public_path") == public_path and row.get("sdk") == "python"
        )
        record = next(row for row in paths if row.get("id") == item["id"])
        operations = set(
            json.loads((checker.ROOT / "sdks/c/abi/operations.json").read_text())["operations"]
        )
        features = {
            feature["id"]
            for feature in json.loads(
                (checker.ROOT / "sdks/conformance/capabilities.json").read_text()
            )["feature_inventory"]
        }
        return item, record, operations, features

    @classmethod
    def c_abi_method_record(cls):
        """The generated facades call Rust operations directly; IshClient.open_storage_connector is a Python path that
        still reaches the C ABI through a generated _ish_core binding (NativeSqliteWalLogger.from_connector, through
        the _open_storage_connector helper). The record is the python_c_abi_method evidence of that real path."""
        item, record, operations, features = cls.real_record("ish.client.IshClient.open_storage_connector")
        record = {**record, "sdk_sources": ["sdks/python/src/ish/client.py", "sdks/python/src/ish/integrations/persistence.py"],
                  "call_evidence": {"kind": "python_source_audit", "evidence": {
                      "kind": "python_c_abi_method", "source": "sdks/python/src/ish/integrations/persistence.py",
                      "symbol": "_open_storage_connector",
                      "path": ["ish.client.IshClient.open_storage_connector", "_open_storage_connector"],
                      "native_call": "_ish_core.NativeSqliteWalLogger.from_connector",
                      "binding": checker.generated_c_abi_binding_record("NativeSqliteWalLogger.from_connector"),
                      "trace": "open_storage_connector reaches the generated NativeSqliteWalLogger.from_connector."}}}
        return item, record, operations, features

    def test_c_abi_method_evidence_checks_python_wrapper_to_generated_method(self):
        import copy

        item, record, operations, features = self.c_abi_method_record()
        self.assertEqual(record["call_evidence"]["evidence"]["kind"], "python_c_abi_method")
        self.assertEqual(
            checker.check_call_path_records({"api_items": [item]}, [record], operations, features),
            [],
        )
        invalid = copy.deepcopy(record)
        invalid["call_evidence"]["evidence"]["native_call"] = "_ish_core.NativeMemoryStore"
        invalid["call_evidence"]["evidence"]["binding"]["symbol"] = "NativeMemoryStore.__init__"
        invalid["call_evidence"]["evidence"]["binding"]["operations"] = ["memory.create"]
        errors = checker.check_call_path_records(
            {"api_items": [item]}, [invalid], operations, features
        )
        self.assertTrue(any("does not call the recorded native method" in error for error in errors), errors)
        mismatched = copy.deepcopy(record)
        mismatched["call_evidence"]["evidence"]["native_call"] = "_ish_core.NativeMemoryStore"
        errors = checker.check_call_path_records(
            {"api_items": [item]}, [mismatched], operations, features
        )
        self.assertTrue(any("does not reach the generated binding" in error for error in errors), errors)

    def test_generated_class_method_binding_checks_class_and_operation(self):
        import copy

        item, record, operations, features = self.c_abi_method_record()
        self.assertEqual(
            checker.check_call_path_records({"api_items": [item]}, [record], operations, features),
            [],
        )
        invalid = copy.deepcopy(record)
        invalid["call_evidence"]["evidence"]["binding"]["operations"] = ["data.blob.store"]
        errors = checker.check_call_path_records(
            {"api_items": [item]}, [invalid], operations, features
        )
        self.assertTrue(any(
            "does not name the recorded operation 'data.blob.store' (Op.DataBlobStore)" in error for error in errors
        ), errors)
        other_class = copy.deepcopy(record)
        other_class["call_evidence"]["evidence"]["binding"]["symbol"] = "NativeMemoryStore.store"
        errors = checker.check_call_path_records(
            {"api_items": [item]}, [other_class], operations, features
        )
        self.assertTrue(any("does not reach the generated binding 'NativeMemoryStore.store'" in error for error in errors), errors)

    def test_completion_paths_verify_generated_adapter_and_rust_chain(self):
        import copy

        for public_path in checker.PYTHON_COMPLETION_PATHS:
            item, record, operations, features = self.real_record(public_path)
            self.assertEqual(
                checker.check_call_path_records({"api_items": [item]}, [record], operations, features),
                [],
                public_path,
            )
            invalid = copy.deepcopy(record)
            invalid["call_evidence"]["evidence"]["bindings"][0]["entry_points"] = ["ish_ffi_call"]
            errors = checker.check_call_path_records(
                {"api_items": [item]}, [invalid], operations, features
            )
            self.assertTrue(any("lacks the generated completion binding" in error for error in errors), errors)
        errors = checker.verify_rust_call_chain(
            "label",
            [
                (checker.C_ABI_ENTRY_SOURCE, "ish_ffi_workflow_graph_run_completion"),
                (checker.C_ABI_ENTRY_SOURCE, "ish_ffi_workflow_graph_run"),
            ],
            ["run_sequence_cancelable"],
        )
        self.assertTrue(any("does not make core call 'run_sequence_cancelable'" in error for error in errors), errors)
        errors = checker.verify_rust_call_chain(
            "label",
            [
                (checker.C_ABI_ENTRY_SOURCE, "ish_ffi_workflow_graph_run_completion"),
                (checker.C_ABI_ENTRY_SOURCE, "ish_ffi_workflow_sequence_run"),
            ],
            [],
        )
        self.assertTrue(any("does not call 'ish_ffi_workflow_sequence_run'" in error for error in errors), errors)

    def test_generated_helper_hops_must_be_invoked(self):
        errors = checker.verify_generated_c_abi_binding(
            "label",
            {
                "source": checker.PYTHON_GENERATED_CORE,
                "symbol": "NativeRunner.run_sync",
                "helpers": ["NativeRunner._not_a_hop"],
                "entry_points": ["ish_ffi_agent_run_completion_v2"],
            },
            set(),
        )
        self.assertTrue(any("is not invoked by" in error for error in errors), errors)
        errors = checker.verify_generated_c_abi_binding(
            "label",
            {
                "source": checker.PYTHON_GENERATED_CORE,
                "symbol": "NativeRunner.run_sync",
                "entry_points": ["ish_ffi_agent_run_completion_v2"],
            },
            set(),
        )
        self.assertTrue(any("does not run the recorded completion entry point" in error for error in errors), errors)

    def test_generated_state_getter_requires_constructor_stored_response(self):
        import copy

        # No public declaration re-exports a generated getter any more (the generated facades are the public API),
        # so check the rule against a package initializer that re-exports NativeSandbox.
        operations = set(json.loads((checker.ROOT / "sdks/c/abi/operations.json").read_text())["operations"])
        item = {"sdk": "python", "public_path": "ish.NativeSandbox.root_dir", "module": "ish",
                "type": "NativeSandbox", "name": "root_dir", "kind": "method"}
        detail = {"binding": {**checker.generated_c_abi_binding_record("NativeSandbox.__init__"),
                              "symbol": "NativeSandbox.root_dir", "state_attribute": "_root_dir",
                              "state_source": "NativeSandbox.__init__"}}
        with tempfile.TemporaryDirectory(dir=checker.ROOT / "sdks/conformance/tests") as temp:
            init = Path(temp) / "__init__.py"
            init.write_text("from . import _ish_core\nNativeSandbox = _ish_core.NativeSandbox\n")
            sources = [str(init.relative_to(checker.ROOT))]
            self.assertEqual(checker.verify_generated_state_getter("label", item, detail, sources, operations), [])
            invalid = copy.deepcopy(detail)
            invalid["binding"]["state_attribute"] = "_handle_copy"
            errors = checker.verify_generated_state_getter("label", item, invalid, sources, operations)
            self.assertTrue(any("does not only return self._handle_copy" in error for error in errors), errors)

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
        path = checker.ROOT / "sdks/conformance/tests/fixtures/SourceOwnershipFixture.java"
        bodies = checker.method_bodies(path, "caseId")
        self.assertTrue(any(checker.names_operation(body, "eval.case_id") for body in bodies))

    def test_constructor_initializer_is_available_for_delegate_evidence(self):
        path = checker.ROOT / "sdks/conformance/tests/fixtures/SourceOwnershipFixture.cs"
        declarations = checker.method_declarations(path, "DataPlanePolicy")
        public = next(item for item in declarations if len(item["parameters"]) == 7)
        self.assertIn(": this(", public["body"])

    def test_nested_java_overloads_are_distinguished_by_declaring_type(self):
        path = checker.ROOT / "sdks/conformance/tests/fixtures/SourceOwnershipFixture.java"
        declarations = checker.method_declarations(path, "get")
        blob_get = next(item for item in declarations if item.get("owner") == "BlobTable")
        self.assertTrue(checker.names_operation(blob_get["body"], "data.blob.get"))
        self.assertTrue(any(item.get("owner") == "ObjectTable" for item in declarations))

    def test_rust_impl_method_extractor_is_method_scoped(self):
        source = """
pub struct Memory { inner: Core }
impl Memory {
    pub fn append(&self, text: &str) -> Result<(), Error> {
        self.inner.append(text)
    }
    pub fn other(&self) {}
}
"""
        body = checker.rust_impl_method_body(source, "Memory", "append")
        self.assertIsNotNone(body)
        self.assertIn("self.inner.append", body)
        self.assertNotIn("fn other", body)
        self.assertIsNone(checker.rust_impl_method_body(source, "Memory", "missing"))

    def test_c_abi_record_requires_operation_in_exact_generated_method_body(self):
        import copy

        item, record, operations, features = self.c_abi_method_record()
        self.assertEqual(
            checker.check_call_path_records({"api_items": [item]}, [record], operations, features),
            [],
        )
        invalid = copy.deepcopy(record)
        # persistence.create is a real operation, but NativeSqliteWalLogger.from_connector does not name it.
        invalid["call_evidence"]["evidence"]["binding"]["operations"] = ["persistence.create"]
        errors = checker.check_call_path_records({"api_items": [item]}, [invalid], operations, features)
        self.assertTrue(any(
            "does not name the recorded operation 'persistence.create'" in error for error in errors
        ), errors)
        unknown = copy.deepcopy(record)
        unknown["call_evidence"]["evidence"]["binding"]["operations"] = ["persistence.no_such_operation"]
        errors = checker.check_call_path_records({"api_items": [item]}, [unknown], operations, features)
        self.assertTrue(any("absent from the ABI manifest" in error for error in errors), errors)

if __name__ == "__main__":
    unittest.main()
