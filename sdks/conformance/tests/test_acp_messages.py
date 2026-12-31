"""The check of the ACP messages in `session_entries` takes what the protocol has and refuses what it has not."""

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from acp_messages import Messages  # noqa: E402


def request(method, params, **more):
    return {"jsonrpc": "2.0", "method": method, "params": params, **more}


def update(**members):
    return request("session/update", {"sessionId": "s", "update": members})


CHUNK = {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "hi"}}


def test_a_conversation_of_the_protocol_is_taken():
    messages = Messages()
    messages.check(True, request("initialize", {"protocolVersion": 1, "clientCapabilities": {}}, id=1))
    messages.check(False, {"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 1}})
    messages.check(True, request("session/prompt", {"sessionId": "s", "prompt": [{"type": "text", "text": "go"}]}, id=2))
    messages.check(False, update(**CHUNK, _meta={"ish": {}}))
    messages.check(False, request("_ish/session_event", {"anything": 1}))
    messages.check(False, {"jsonrpc": "2.0", "id": 2, "result": {"stopReason": "end_turn"}})


@pytest.mark.parametrize(
    ("from_client", "message", "says"),
    [
        (False, update(**{**CHUNK, "sessionUpdate": "agent_words"}), "not a message"),
        (False, update(sessionUpdate="agent_message_chunk"), "content is missing"),
        (False, update(sessionUpdate="tool_call_update", toolCallId=5), "toolCallId is no string"),
        (False, request("session/updates", {}), "is no request"),
        (True, request("session/new", {"cwd": "/w"}, id=1), "mcpServers is missing"),
        (False, {"jsonrpc": "2.0", "id": 9, "result": {}}, "an answer to no request"),
        (False, {"id": 1, "result": {}}, "no JSON-RPC"),
    ],
)
def test_what_the_protocol_does_not_have_is_refused(from_client, message, says):
    with pytest.raises(AssertionError, match=says):
        Messages().check(from_client, message)


def test_an_answer_is_checked_as_the_answer_to_its_request():
    messages = Messages()
    messages.check(True, request("session/prompt", {"sessionId": "s", "prompt": []}, id=1))
    with pytest.raises(AssertionError, match="stopReason"):
        messages.check(False, {"jsonrpc": "2.0", "id": 1, "result": {"stopReason": "tired"}})
