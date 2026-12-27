"""The case kind `session_entries`: one agent whose sessions are driven through one entry point (`entry`: sdk, http or acp).

`run.py` is the client of all three (see session_entries.py). `http` prints the port of `Agent.serve_http` and serves until standard
input ends; `acp` is `Agent.serve_acp`; `sdk` runs the calls that arrive as JSON lines on standard input, one line of answer each."""

from __future__ import annotations

import json
import os
import sys
from collections.abc import Callable
from typing import Any

import python_host as host
from python_sessions import Observed

from ish import Agent, Persistence, Plan, Sandbox, SecretMasker, Skills
from ish.errors import IshError


def _sdk_calls(agent: Agent) -> dict[str, Callable[[dict], Any]]:
    held: dict[str, Any] = {}

    def opened(session: Any, after: int = 0) -> Any:
        held["session"], held["events"] = session, session.events(after_sequence=after)
        return session.id()

    def fork(call: dict) -> Any:
        source = held["session"]
        copy = opened(source.fork(**({"checkpoint_id": call["checkpoint_id"]} if "checkpoint_id" in call else {})))
        source.close()
        return copy

    return {
        "start": lambda call: opened(agent.start_session(**{name: value for name, value in call.items() if name != "do"})),
        "load": lambda call: opened(agent.load_session(call["session_id"]), call.get("after_sequence", 0)),
        "event": lambda _call: held["events"].next(),
        "prompt": lambda call: held.update(turn=held["session"].prompt(call["text"])),
        "turn_event": lambda _call: held["turn"].next(),
        "cancel": lambda _call: held["session"].cancel(),
        "answer_permission": lambda call: held["session"].answer_permission(call["request_id"], call["option_id"]),
        "set_mode": lambda call: held["session"].set_mode(call["mode"]),
        "set_config": lambda call: held["session"].set_config(call["key"], call["value"]),
        "answer_question": lambda call: held["session"].answer_question(call["request_id"], selected=call["selected"]),
        "answer_plan": lambda call: held["session"].answer_plan(call["request_id"], call["decision"], mode=call["mode"]),
        "restore_checkpoint": lambda call: held["session"].restore_checkpoint(call["checkpoint_id"], call["restore"]),
        "clear_checkpoint_files": lambda _call: held["session"].clear_checkpoint_files(),
        "enqueue": lambda call: held["session"].enqueue([{"type": "text", "text": call["text"]}], delivery=call["delivery"],
                                                       message_id=call["message_id"]),
        "add_folder": lambda call: held["session"].register_folder(call["path"]),
        "set_trust": lambda call: held["session"].set_trust(call["path"], call["decision"], call["content_hash"]),
        "jobs": lambda _call: held["session"].jobs(),
        "end_job": lambda call: held["session"].end_job(call["job_id"]),
        "fork": fork,
        "set_title": lambda call: held["session"].set_title(call["title"]),
        "compact": lambda call: held["session"].compact(instructions=call["instructions"]),
        "job_output": lambda call: held["session"].job_output(call["job_id"], position=0),
        "history": lambda call: held["session"].history(**{name: call[name] for name in ("before", "limit") if name in call}),
        "search": lambda call: agent.search_sessions(call["query"]),
        "close": lambda _call: held["session"].close(),
    }


def _say(value: Any) -> None:
    print(json.dumps(value, separators=(",", ":")), flush=True)


def run_session_entries(case: dict) -> None:
    masker = SecretMasker() if "secret" in case else None
    if masker is not None:
        masker.register(case["secret"])
    functions = Observed(case)
    skills = Skills() if "skills" in case else None
    for skill in case.get("skills", []):
        skills.register(skill["name"], skill["content"], description=skill["description"])
    endpoint = {} if "keyless" in case else {"base_url": os.environ["ISH_CONFORMANCE_MOCK_URL"], "api_key": "conformance-test-key"}
    model: dict = {"model_handler": functions.model} if "model" in case else {"model_config": {"provider": "openai_chat", "name": "gpt-4.1", **endpoint}}
    agent = Agent(
        name="conformance-session", instructions="answer briefly", **model,
        persistence=Persistence(path=os.path.join(case["storage_path"], "sessions.db")), sandbox=Sandbox(root_dir=case["workspace"]), plan=Plan(),
        context_window_tokens=case["context_window_tokens"], tools=functions.tools(case.get("tools", [])),
        max_tool_result_chars=case.get("max_tool_result_chars"), secret_masker=masker, skills=skills,
    )
    if case["entry"] == "acp":
        agent.serve_acp(settings_files=case["settings_files"])
        return
    if case["entry"] == "http":
        server = agent.serve_http(allow_session_cwd=True, allow_stdio_mcp_servers=True, auth_token="conformance")
        _say({"port": server.address().port})
        sys.stdin.read()
        server.close()
        return
    calls = _sdk_calls(agent)
    for line in sys.stdin:
        call = json.loads(line)
        try:
            _say({"ok": host.wire(calls[call["do"]](call))})
        except IshError as error:
            _say({"code": error.code, "error": error.message})
