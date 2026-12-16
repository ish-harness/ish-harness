"""An operation the description names no host handler for takes the plain call path in every SDK (`ish_ffi_call`, under the
cancellation when it has one), never the handler-taking path (`ish_ffi_call_with_completion_handlers`): the dispatch path is
the description's, not the SDK's."""

import json
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
DESCRIPTION = json.loads((ROOT / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))
SOURCES = {
    "python": [ROOT / "sdks/python/src/ish/facades.py", ROOT / "sdks/python/src/ish/client.py"],
    "go": [ROOT / "sdks/go/ish/facades.go", ROOT / "sdks/go/ish/client.go"],
}
HANDLER_CALL = {"python": re.compile(r"\brun_handlers\("), "go": re.compile(r"\brunHandlersAs\[")}
PLAIN_CALL = {"python": re.compile(r"\brun_operation\("), "go": re.compile(r"\brunOperationAs\[")}


def handler_free_cancellable() -> list[str]:
    plain = {m["op"] for m in DESCRIPTION["client_methods"] if m.get("cancellable")}
    named = set()
    for facade in DESCRIPTION["facades"].values():
        for m in facade["methods"]:
            (named if m["handlers"] else plain).add(m["op"]) if m.get("cancellable") or m["handlers"] else None
    return sorted(plain - named)


def lines_of(sdk: str, op: str) -> list[str]:
    needle = json.dumps(op)
    return [line for path in SOURCES[sdk] for line in path.read_text(encoding="utf-8").splitlines() if needle in line]


def test_the_run_step_operation_names_no_handler_and_is_cancellable():
    assert "workflow.run_step" in handler_free_cancellable()


def test_a_handler_free_cancellable_operation_never_takes_the_handler_path():
    for sdk in SOURCES:
        for op in handler_free_cancellable():
            lines = lines_of(sdk, op)
            assert lines, (sdk, op)
            assert not any(HANDLER_CALL[sdk].search(line) for line in lines), (sdk, op)
            assert any(PLAIN_CALL[sdk].search(line) for line in lines), (sdk, op)


def test_an_operation_that_names_handlers_still_takes_the_handler_path():
    for sdk in SOURCES:
        lines = lines_of(sdk, "data_policy.engine.check")
        assert any(HANDLER_CALL[sdk].search(line) for line in lines), sdk
        assert not any(PLAIN_CALL[sdk].search(line) for line in lines), sdk
