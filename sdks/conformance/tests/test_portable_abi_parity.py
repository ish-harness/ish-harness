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
                'def invoke_core(name):\n    return native_call(name)\n'
                'def route(client):\n    return invoke_core("server.route")\n'
            )
            self.assertTrue(checker.operation_reaches_binding("python", root, "server.route"))
            (root / "wrapper.py").write_text(
                'def unused():\n    return "server.route"\n'
                'def invoke_core(name):\n    return native_call(name)\n'
            )
            self.assertFalse(checker.operation_reaches_binding("python", root, "server.route"))

    def test_go_generic_helper_call_is_followed_only_to_a_bridged_helper(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            helper = 'func runOp[R any](op string) R {\n\treturn core.Call[R](op)\n}\n'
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


    def test_a_call_through_a_helper_chain_and_a_dispatch_table_reaches_the_binding_only_when_the_chain_ends_in_one(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            chain = (
                'def run_call(x):\n    return native_call(x)\n'
                'def send_handlers(op):\n    return run_call(op)\n'
                'SENDS = {"handlers": send_handlers}\n'
                'def host_send(op, via):\n    return SENDS[via](op)\n'
                'def call_host(op, via):\n    return host_send(op, via)\n'
                'def send(via):\n    return call_host("a2a.message.send", via)\n'
            )
            (root / "wrapper.py").write_text(chain)
            self.assertTrue(checker.operation_reaches_binding("python", root, "a2a.message.send"))
            # the table hands out a callable that never crosses the boundary: no evidence
            (root / "wrapper.py").write_text(chain.replace("return run_call(op)", "return noop(op)"))
            self.assertFalse(checker.operation_reaches_binding("python", root, "a2a.message.send"))
            # the runner exists but nothing that spells the operation reaches it
            (root / "wrapper.py").write_text(
                'def run_call(x):\n    return native_call(x)\n'
                'def build():\n    return "a2a.message.send"\n'
            )
            self.assertFalse(checker.operation_reaches_binding("python", root, "a2a.message.send"))

    def test_a_builder_that_spells_the_operation_and_a_runner_that_sends_it_count_when_one_entry_uses_both(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "Wrapper.java").write_text(
                "class W {\n  void start(String e) { Ish.library().spawn(e); }\n  void run(String e) { start(e); }\n"
                "  Object prepare() { return \"a2a.message.send\"; }\n  void send() { run(prepare()); }\n}\n"
            )
            self.assertTrue(checker.operation_reaches_binding("java", root, "a2a.message.send"))
            (root / "Wrapper.java").write_text(
                "class W {\n  void start(String e) { Ish.library().spawn(e); }\n  Object prepare() { return \"a2a.message.send\"; }\n}\n"
            )
            self.assertFalse(checker.operation_reaches_binding("java", root, "a2a.message.send"))


if __name__ == "__main__":
    unittest.main()
