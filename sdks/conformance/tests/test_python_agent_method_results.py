"""An Agent method that sends the composed agent returns what the description says it returns: nothing, a new object, the whole
answer or its one member, in the sync and the async form."""

import copy
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "sdks/generator/emit"))
import python_sdk  # noqa: E402

DESCRIPTION = json.loads((ROOT / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))
# the emitters read this part of runtime.json, which api.json leaves out
DESCRIPTION["runtime"]["agent"] = json.loads((ROOT / "sdks/generator/describe/runtime.json").read_text(encoding="utf-8"))["agent"]
OPENS = next(m for m in DESCRIPTION["classes"]["Agent"]["methods"] if m["result"]["kind"] == "object" and m["call"]["kind"] == "self_request")


def bodies(result: dict) -> tuple[str, str]:
    return python_sdk.Emitter(copy.deepcopy(DESCRIPTION)).session_bodies({**copy.deepcopy(OPENS), "result": result})


def test_the_whole_answer_is_returned():
    sync, asynchronous = bodies({"kind": "whole", "type": {"k": "type", "name": OPENS["response"]}})
    assert sync.startswith("        return agent_operation(self, ") and sync.endswith(")\n")
    assert asynchronous.startswith("        return await agent_operation_async(self, ") and asynchronous.endswith(")\n")
    assert "adopt_object" not in sync + asynchronous


def test_the_one_member_of_an_answer_is_returned():
    sync, asynchronous = bodies({"kind": "bare", "field": "session_id", "name": "session_id", "type": {"k": "string"}, "nullable": False})
    assert sync.startswith("        return agent_operation(self, ") and sync.endswith(", lambda answer: answer.session_id)\n")
    assert asynchronous.startswith("        return await agent_operation_async(self, ") and asynchronous.endswith(", lambda answer: answer.session_id)\n")


def test_an_acknowledged_call_returns_nothing_and_an_opened_object_is_adopted():
    for body in bodies({"kind": "ack"}):
        assert "return" not in body
    for body in bodies(OPENS["result"]):
        assert body.count("\n") == 1 and f", lambda answer: adopt_object({OPENS['result']['class']}, " in body
