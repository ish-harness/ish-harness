"""An operation the description names no host handler for takes the plain call path in every SDK (`ish_ffi_call`, under the
cancellation when it has one), never the handler-taking path (`ish_ffi_call_with_completion_handlers`): the dispatch path is
the description's, not the SDK's."""

import json
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
DESCRIPTION = json.loads((ROOT / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))
SOURCES = {
    "python": sorted((ROOT / "sdks/python/src/ish").glob("*.py")),
    "go": sorted((ROOT / "sdks/go/ish").glob("*.go")),
}
HANDLER_CALL = {"python": re.compile(r"\b(?:run_handlers|call_host|call_host_async)\("), "go": re.compile(r"\bcore\.CallHandlers\[")}
PLAIN_CALL = {"python": re.compile(r"\brun_operation\("), "go": re.compile(r"\bcore\.(?:CallCancellable\[|NewPulls\()")}  # Go makes a stream's pulls in its runtime (`Turn.send`, checked below)
# 0.2.0: an operation runs with host handlers exactly when the description marks it `entry_only` (its C entry takes the handlers:
# agent.run, data_policy.engine.*, mcp.server.*, a2a.message.send); every other cancellable operation is plain.


def handler_free_cancellable() -> list[str]:
    return sorted(op for op, spec in DESCRIPTION["operations"].items() if spec["cancellable"] and not spec["entry_only"] and not spec["internal"])


def lines_of(sdk: str, op: str) -> list[str]:
    needle = json.dumps(op)
    return [line for path in SOURCES[sdk] for line in path.read_text(encoding="utf-8").splitlines() if needle in line]


def test_the_run_step_operation_names_no_handler_and_is_cancellable():
    assert "workflow.run_step" in handler_free_cancellable()


def test_a_handler_free_cancellable_operation_never_takes_the_handler_path():
    for sdk in SOURCES:
        for op in handler_free_cancellable():
            lines = lines_of(sdk, op)
            # Whether an SDK spells the operation at all is check_sdk_ops_generated's property; the path is checked where it is spelled.
            assert lines or sdk == "go", (sdk, op)
            assert not any(HANDLER_CALL[sdk].search(line) for line in lines), (sdk, op)
            assert not lines or any(PLAIN_CALL[sdk].search(line) for line in lines), (sdk, op)


def test_an_operation_that_names_handlers_still_takes_the_handler_path():
    for sdk in SOURCES:
        lines = lines_of(sdk, "data_policy.engine.check")
        assert any(HANDLER_CALL[sdk].search(line) for line in lines), sdk
        assert not any(PLAIN_CALL[sdk].search(line) for line in lines), sdk


def test_pythons_plain_calls_take_the_plain_path():
    kernel = (ROOT / "sdks/python/src/ish/_kernel.py").read_text(encoding="utf-8")
    body = re.search(r"^def run_operation\(.*?(?=^\S)", kernel, re.M | re.S).group(0)
    assert "return run_call(_ops.CALL, " in body and not HANDLER_CALL["python"].search(body)
    # one plain path: nothing else in the SDK makes that call, and Rust shapes every request at the entry it is sent to
    sources = "".join(path.read_text(encoding="utf-8") for path in SOURCES["python"])
    assert len(re.findall(r"\brun_call\(_ops\.CALL\b", sources)) == 1


def test_gos_pulls_take_the_plain_path():
    runtime = (ROOT / "sdks/go/internal/core/core.go").read_text(encoding="utf-8")
    bodies = {name: re.search(rf"^func {receiver}{name}\b.*?^}}", runtime, re.M | re.S).group(0)
              for receiver, name in (("", "NextEvent"), (r"\(t Turn\) ", "take"), (r"\(t Turn\) ", "send"))}
    assert "turn.take(p.operation, " in bodies["NextEvent"] and "t.send(" in bodies["take"]
    # the stream's own wait entry with no handler and no fallback, or the same call made on this goroutine
    assert 'return RunEntry(cancellation, "ish_ffi_host_stream_wait", request, NewSession(cancellation, nil, nil, allowAsync, nil), 0)' in bodies["send"]
    assert "library.HostStreamWait(request)" in bodies["send"]
    assert not any("CallHandlers" in body for body in bodies.values())
