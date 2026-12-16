import importlib.util
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory

SCRIPT = Path(__file__).resolve().parents[1] / "check_portable_abi_parity.py"
SPEC = importlib.util.spec_from_file_location("check_portable_abi_parity", SCRIPT)
checker = importlib.util.module_from_spec(SPEC)
assert SPEC and SPEC.loader
sys.modules[SPEC.name] = checker
SPEC.loader.exec_module(checker)


class PortableAbiParityTests(unittest.TestCase):
    def test_operation_in_comments_does_not_count_but_call_literal_does(self):
        source = '// client.call("server.route", {})\nclient.call("server.response_plan", {});\n'
        cleaned = checker.without_comments("typescript", source)
        self.assertNotIn('"server.route"', cleaned)
        self.assertIn('"server.response_plan"', cleaned)

    def test_operation_must_be_reached_from_a_callable_binding(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "wrapper.py").write_text(
                'def unused():\n    return "server.route"\n'
                'def invoke_core(name):\n    return _kernel.call(name)\n'
                'def route(client):\n    return invoke_core("server.route")\n'
            )
            self.assertTrue(checker.operation_reaches_binding("python", root, "server.route"))
            (root / "wrapper.py").write_text(
                'def unused():\n    return "server.route"\n'
                'def invoke_core(name):\n    return _kernel.call(name)\n'
            )
            self.assertFalse(checker.operation_reaches_binding("python", root, "server.route"))

    def test_go_generic_helper_call_is_followed_only_to_a_bridged_helper(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            helper = 'func runOp[R any](op string) R {\n\treturn runEntryAs[R](op)\n}\n'
            (root / "wrapper.go").write_text(
                'package x\n' + helper + 'func Route() R {\n\treturn runOp[Resp]("server.route")\n}\n'
            )
            self.assertTrue(checker.operation_reaches_binding("go", root, "server.route"))
            # the helper never reaches a native call: the generic call is not evidence
            (root / "wrapper.go").write_text(
                'package x\nfunc runOp[R any](op string) R {\n\treturn noop[R](op)\n}\n'
                'func Route() R {\n\treturn runOp[Resp]("server.route")\n}\n'
            )
            self.assertFalse(checker.operation_reaches_binding("go", root, "server.route"))


if __name__ == "__main__":
    unittest.main()
