"""The case kind `session_functions`: an agent's own functions in its sessions, through the public surface of the SDK (`Agent.start_session`,
`load_session`, `serve_http`, `serve_acp`). The member `session` of a case says what the agent has, what its model answers and how the
session is driven; every runner reports the same observation."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import threading
import urllib.request
from typing import Any

from ish import Agent, Persistence, Subagent, Tool
from ish.errors import IshError
from ish.types import ModelResponse, ToolCall

WAIT = 30.0  # seconds: the longest any wait takes before the case fails
ACP_CHILD = "ISH_CONFORMANCE_ACP_CHILD"


class Observed:
    """The functions of one agent and what they saw."""

    def __init__(self, spec: dict) -> None:
        self.spec = spec
        self.lock = threading.Lock()
        self.calls: list = []
        self.events: list = []
        self.policy: list = []
        self.requests: list = []
        self.started = threading.Event()
        self.cancelled = threading.Event()
        self.meeting = threading.Barrier(2)

    def function(self, name: str, behaviour: str | None):
        def run(arguments: Any, cancellation: Any) -> str:
            given = arguments.get("order", arguments.get("prompt"))
            with self.lock:
                self.calls.append(f"{name} {given}")
            if behaviour == "meet":  # returns only while the other session's call is in flight too
                self.meeting.wait(WAIT)
            if behaviour == "wait_for_cancel":
                self.started.set()
                if cancellation.wait(WAIT):
                    self.cancelled.set()
            return f"{name} handled {given}"

        return run

    def model(self, request: Any, _chunks: Any) -> ModelResponse:
        """The first entry of `model` whose `match` (and `requires`, when it has one) is in the messages answers."""
        text = json.dumps(request.messages)
        with self.lock:
            self.requests.append(request)
        reply = next(entry for entry in self.spec["model"] if entry["match"] in text and entry.get("requires", "") in text)
        calls = [ToolCall(id=call["id"], name=call["name"], arguments=call["arguments"]) for call in reply.get("tool_calls", [])]
        return ModelResponse(content=reply.get("content"), tool_calls=calls)

    def decide(self, request: Any) -> Any:
        with self.lock:
            self.policy.append({"action": request["action"], "target_tool": request["target_tool"], "payload": request["payload"]})
        return {"allowed": request["payload"] not in self.spec["policy_denies"], "reason": "denied by the policy"}

    def event(self, event: Any) -> None:
        with self.lock:
            self.events.append({"type": event.event_type, "members": sorted(event.data) if isinstance(event.data, dict) else None})
        if self.spec["on_event"] == "fail":
            raise ValueError("the event function failed")

    def agent(self, store: Persistence | None, tools: list | None = None) -> Agent:
        """The agent of the case, built from public values only; `tools` replaces the case's own."""
        spec = self.spec
        members: dict[str, Any] = {"name": "clerk", "instructions": "Answer briefly.", "persistence": store}
        if "model" in spec:
            members["model_handler"] = self.model
        else:
            members["model_config"] = {"provider": "openai_chat", "name": "gpt-4.1", "base_url": os.environ["ISH_CONFORMANCE_MOCK_URL"],
                                       "api_key": "conformance-test-key"}
        if "policy_denies" in spec:
            members.update(policy_handler=self.decide, sanitize_literal_arguments=True)
        if "on_event" in spec:
            members["on_event"] = self.event
        if spec.get("persistence_hooks"):
            members["persistence_hooks"] = {"start_trace": lambda arguments, cancellation: None}
        return Agent(
            tools=[self.tool(tool) for tool in (spec.get("tools", []) if tools is None else tools)],
            workflows=[self.tool(tool) for tool in spec.get("workflows", [])],
            subagents=[Subagent(item["name"], item["description"], self.function(item["name"], None)) for item in spec.get("subagents", [])],
            **members)

    def tool(self, item: dict) -> Tool:
        return Tool(item["name"], item["description"], "order: string", self.function(item["name"], item.get("behaviour")),
                    read_only=item.get("read_only"), requires_approval=bool(item.get("requires_approval")))

    def report(self) -> dict:
        """What the functions saw: the calls in order, the policy requests, the tools offered with the first model request and the tool
        results the last one carried."""
        with self.lock:
            offered = [tool["function"]["name"] for tool in self.requests[0].tools or []] if self.requests else []
            messages = self.requests[-1].messages if self.requests else []
            results = ["".join(part["text"] for part in message["content"]) for message in messages if message["role"] == "tool"]
            return {"calls": list(self.calls), "policy": list(self.policy), "offered": sorted(offered), "tool_results": results,
                    "event_types": [event["type"] for event in self.events]}


def outcome(call: Any) -> dict:
    """The answer of a run or a turn, or the code of the error it ended with."""
    try:
        answer = call()
    except IshError as error:
        return {"code": error.code}
    return {"content": answer.content, "stop_reason": answer.stop_reason}


def turn(observed: Observed, session: Any, prompt: str, answers: list, permissions: list, cancel: bool = False) -> dict:
    """One turn of a session read to its end; each permission request is recorded and gets the next of `answers`."""
    stream = session.prompt(prompt)
    for event in stream:
        if event.event_type == "permission_requested":
            permissions.append({"tool": event.data["tool"], "arguments": event.data["arguments"], "calls_before": list(observed.calls),
                                "options": [option["option_id"] for option in event.data["options"]]})
            session.answer_permission(event.data["request_id"], answers.pop(0))
        if cancel and event.event_type == "tool_start":
            if not observed.started.wait(WAIT):
                raise RuntimeError("the function never started")
            session.cancel()
    return outcome(stream.result)


def session_options(spec: dict) -> dict:
    """The options of the case's session: the ones it gives, none by default."""
    return {name: spec[name] for name in ("mode", "interactive") if name in spec}


def drive_session(spec: dict, store: Persistence) -> dict:
    """Every prompt as a turn of one session."""
    observed, permissions, answers = Observed(spec), [], list(spec.get("answers", []))
    session = observed.agent(store).start_session(**session_options(spec))
    try:
        turns = [turn(observed, session, prompt, answers, permissions) for prompt in spec["prompts"]]
    finally:
        session.close()
    out = {"turns": turns, "permissions": permissions, "function_cancelled": False, **observed.report()}
    if spec.get("as_in_run"):  # the same agent and prompts through `run`: the same outcome, functions, policy requests and events
        run = Observed(spec)
        agent = run.agent(None)
        turns_of_run = [outcome(lambda prompt=prompt: agent.run(prompt)) for prompt in spec["prompts"]]
        out["as_in_run"] = {"turns": turns_of_run == turns, "calls": run.calls == observed.calls, "policy": run.policy == observed.policy,
                            "events": run.events == observed.events}
    return out


def drive_cancel(spec: dict, store: Persistence) -> dict:
    """The first prompt is cancelled while its function runs; the session then answers the others."""
    observed = Observed(spec)
    session = observed.agent(store).start_session()
    try:
        turns = [turn(observed, session, prompt, [], [], index == 0) for index, prompt in enumerate(spec["prompts"])]
        cancelled = bool(observed.calls) and observed.cancelled.wait(WAIT)
    finally:
        session.close()
    out = {"turns": turns, "permissions": [], "function_cancelled": cancelled, **observed.report()}
    del out["tool_results"]  # whether the abandoned call's late result or Rust's note about it is in the history is a race the case does not decide
    return out


def drive_two_sessions(spec: dict, store: Persistence) -> dict:
    """One agent, one session per prompt, both turns at once."""
    observed = Observed(spec)
    agent = observed.agent(store)
    sessions = [agent.start_session() for _ in spec["prompts"]]
    turns: list = [None] * len(sessions)

    def run(index: int) -> None:
        turns[index] = turn(observed, sessions[index], spec["prompts"][index], [], [])

    threads = [threading.Thread(target=run, args=(index,), daemon=True) for index in range(len(sessions))]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join(2 * WAIT)
    for session in sessions:
        session.close()
    return {"turns": turns, "calls": sorted(observed.calls)}


def drive_load(spec: dict, store: Persistence, path: str) -> dict:
    """A session started by the first of `agents` (each a list of tools) and loaded by every later one from the store reopened on the same
    file; one prompt per agent."""
    turns, permissions, answers, ids, observed = [], [], list(spec.get("answers", [])), [], []
    for index, tools in enumerate(spec["agents"]):
        observed.append(Observed(spec))
        if index:
            store = Persistence(path=path)
        agent = observed[-1].agent(store, tools)
        session = agent.load_session(ids[0]) if index else agent.start_session(**session_options(spec))
        ids.append(session.id())
        turns.append(turn(observed[-1], session, spec["prompts"][index], answers, permissions))
        session.close()
        store.close()
    reports = [seen.report() for seen in observed]
    return {"turns": turns, "permissions": permissions, "same_session": len(set(ids)) == 1, "calls": [report["calls"] for report in reports],
            "offered": [report["offered"] for report in reports], "tool_results": reports[-1]["tool_results"]}


def drive_http(spec: dict, store: Persistence) -> dict:
    """The session API of `serve_http`, driven by a plain HTTP client."""
    observed = Observed(spec)
    server = observed.agent(store).serve_http(port=0, auth_token="conformance")
    address = server.address()

    def post(path: str, body: dict) -> tuple[int, str]:
        request = urllib.request.Request(f"http://{address.host}:{address.port}{path}", json.dumps(body).encode(), method="POST",
                                         headers={"Content-Type": "application/json", "Authorization": "Bearer conformance"})
        with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(request, timeout=WAIT) as response:
            return response.status, response.read().decode()

    try:
        created, body = post("/api/sessions", {})
        prompted, stream = post(f"/api/sessions/{json.loads(body)['session_id']}/prompt", {"text": spec["prompts"][0]})
    finally:
        server.close()
    events = sse_events(stream)
    results = [{key: payload[key] for key in ("name", "status", "result")} for kind, payload in events if kind == "tool_end"]
    return {"status": [created, prompted], "calls": observed.calls, "tool_results": results,
            "text": "".join(payload["text"] for kind, payload in events if kind == "token"),
            "stop_reason": [payload["stop_reason"] for kind, payload in events if kind == "turn_end"]}


def sse_events(stream: str) -> list[tuple[str, Any]]:
    """The kind and payload of every event of a Server-Sent Events reply."""
    lines = [line for line in stream.split("\n") if line.startswith("data: ")]
    events = [json.loads(line[len("data: "):]) for line in lines]
    return [(event["kind"], event["payload"]) for event in events]


class AcpClient:
    """A client of the Agent Client Protocol over a child process's standard input and output, one JSON-RPC message per line."""

    def __init__(self) -> None:
        self.child = subprocess.Popen([sys.executable, *sys.argv], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, encoding="utf-8",
                                      env={**os.environ, ACP_CHILD: "1"})
        self.watchdog = threading.Timer(2 * WAIT, self.child.kill)  # a child that never answers ends the reads below
        self.watchdog.start()
        self.next_id = 0
        self.updates: list = []

    def request(self, method: str, params: dict) -> dict:
        self.next_id += 1
        self.child.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params}) + "\n")
        self.child.stdin.flush()
        while True:
            line = self.child.stdout.readline()
            if not line:
                raise RuntimeError(f"the ACP server ended before it answered {method}")
            message = json.loads(line)
            if message.get("method") == "session/update":
                self.updates.append(message["params"]["update"])
            elif message.get("id") == self.next_id and "method" not in message:
                return message

    def close(self) -> int:
        self.child.stdin.close()
        code = self.child.wait(WAIT)
        self.watchdog.cancel()
        return code


def acp_child(spec: dict) -> None:
    """The child process of `drive_acp`: the agent of the case, served on standard input and output until the client closes them."""
    Observed(spec).agent(None).serve_acp()


def drive_acp(spec: dict, folder: str) -> dict:
    client = AcpClient()
    initialized = client.request("initialize", {"protocolVersion": 1, "clientCapabilities": {}})
    created = client.request("session/new", {"cwd": folder, "mcpServers": []})
    answered = client.request("session/prompt", {"sessionId": created["result"]["sessionId"], "prompt": [{"type": "text", "text": spec["prompts"][0]}]})
    exit_code = client.close()
    updates = client.updates
    return {"protocol_version": initialized["result"]["protocolVersion"],
            "tool_results": [{"status": update["status"], "result": update["rawOutput"]} for update in updates if update["sessionUpdate"] == "tool_call_update"],
            "text": "".join(update["content"]["text"] for update in updates if update["sessionUpdate"] == "agent_message_chunk"),
            "stop_reason": answered.get("result", {}).get("stopReason"), "error": answered.get("error", {}).get("message"), "exit_code": exit_code}


def session_functions(case: dict) -> dict:
    """The observation of a `session_functions` case; an agent the SDK or Rust refuses gives the refusal's code and the member it names."""
    spec, folder = case["session"], case["storage_path"]
    os.makedirs(folder, exist_ok=True)
    path = os.path.join(folder, "sessions.db")
    if spec["drive"] == "acp":
        return drive_acp(spec, folder)
    with Persistence(path=path) as store:
        if spec["drive"] == "two_sessions":
            return drive_two_sessions(spec, store)
        if spec["drive"] == "load":
            return drive_load(spec, store, path)
        if spec["drive"] == "http":
            return drive_http(spec, store)
        if spec["drive"] == "cancel":
            return drive_cancel(spec, store)
        try:
            return drive_session(spec, store)
        except IshError as error:
            named = [name for name in ("persistence_hooks", "host_persistence") if name in error.message]
            return {"refused": error.code, "names_the_member": bool(named)}
