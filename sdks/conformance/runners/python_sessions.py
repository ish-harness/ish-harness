"""The case kind `session_functions`: an agent's own functions in its sessions, through the public surface of the SDK (`Agent.start_session`,
`load_session`; `serve_http` and `serve_acp` with them are the case kind `session_entries`). The member `session` of a case says
what the agent has, what its model answers and how the session is driven; every runner reports the same observation."""

from __future__ import annotations

import gc
import json
import os
import shutil
import threading
import time
import urllib.request
from pathlib import Path
from typing import Any

import python_host
from ish import Agent, Fleet, Persistence, Sandbox, SecretMasker, Subagent, Tool
from ish.errors import IshError
from ish.types import ModelResponse, ToolCall

WAIT = 30.0  # seconds: the longest any wait takes before the case fails
BEHAVIOURS = ("answer", "meet", "wait_for_cancel", "throw", "call_session", "hold")  # what a function of the case does; `answer` when it names none


class Observed:
    """The functions of one agent and what they saw."""

    def __init__(self, spec: dict) -> None:
        self.spec = spec
        self.lock = threading.Lock()
        self.calls: list = []
        self.events: list = []
        self.policy: list = []
        self.requests: list = []
        self.session: Any = None  # the session the function of `call_session` calls
        self.session_calls: list = []
        self.token = ""  # what stands for the case's `secret` wherever the model can see it
        self.started = threading.Event()
        self.cancelled = threading.Event()
        self.meeting = threading.Barrier(2)

    def function(self, item: dict):
        name, behaviour = item["name"], item.get("behaviour", "answer")
        if behaviour not in BEHAVIOURS:
            raise ValueError(f"unknown behaviour '{behaviour}' of '{name}'")

        def run(arguments: Any, cancellation: Any) -> str:
            given = arguments.get("order", arguments.get("prompt"))
            with self.lock:
                self.calls.append(f"{name} {given}")
                if "calls_file" in self.spec:  # a session_entries case: run.py reads the calls there
                    with open(self.spec["calls_file"], "a", encoding="utf-8") as file:
                        file.write(f"{name} {given}\n")
            if behaviour == "meet":  # returns only while the other session's call is in flight too
                self.meeting.wait(WAIT)
            if behaviour == "wait_for_cancel":
                self.started.set()
                if cancellation.wait(WAIT):
                    self.cancelled.set()
            if behaviour == "hold":  # outlasts the cancellation of its call, until run.py lets it go
                if not cancellation.wait(WAIT):
                    raise RuntimeError("the call was never cancelled")
                deadline = time.monotonic() + WAIT
                while not os.path.exists(self.spec["calls_file"] + ".release"):
                    if time.monotonic() > deadline:
                        raise RuntimeError("the call was never released")
                    time.sleep(0.01)
            if behaviour == "throw":
                raise ValueError(f"{name} failed on {given}")
            if behaviour == "call_session":
                for call in item["session_calls"]:
                    answer = call_session(self.session, call)
                    with self.lock:
                        self.session_calls.append(answer)
            return item.get("result", f"{name} handled {given}")

        return run

    def model(self, request: Any, _chunks: Any) -> ModelResponse:
        """The first entry of `model` whose `match` (and `requires`, when it has one) is in the messages answers; an argument `$secret` is
        the token of the case's secret."""
        text = json.dumps(request.messages)
        with self.lock:
            self.requests.append(request)
        reply = next(entry for entry in self.spec["model"] if entry["match"] in text and entry.get("requires", "") in text)
        if "throw" in reply:
            raise ValueError(reply["throw"])
        calls = [ToolCall(id=call["id"], name=call["name"], arguments={key: self.token if value == "$secret" else value for key, value in call["arguments"].items()})
                 for call in reply.get("tool_calls", [])]
        return ModelResponse(content=reply.get("content"), tool_calls=calls, prompt_tokens=reply.get("prompt_tokens"))

    def decide(self, request: Any) -> Any:
        with self.lock:
            self.policy.append({"action": request["action"], "target_tool": request["target_tool"], "payload": request["payload"]})
        if "policy_throws" in self.spec:
            raise ValueError(self.spec["policy_throws"])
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
        if "policy_denies" in spec or "policy_throws" in spec:
            members.update(policy_handler=self.decide, sanitize_literal_arguments=True)
        if "on_event" in spec:
            members["on_event"] = self.event
        if "max_tool_result_chars" in spec:
            members["max_tool_result_chars"] = spec["max_tool_result_chars"]
        if "operation_tools" in spec:  # tools Rust runs itself, as descriptors
            members["context_tools"] = spec["operation_tools"]
        if spec.get("persistence_hooks"):
            members["persistence_hooks"] = {"start_trace": lambda arguments, cancellation: None}
        return Agent(
            tools=self.tools(spec.get("tools", []) if tools is None else tools), workflows=self.tools(spec.get("workflows", [])),
            subagents=[Subagent(item["name"], item["description"], self.function(item)) for item in spec.get("subagents", [])],
            **members)

    def tool(self, item: dict) -> Tool:
        return Tool(item["name"], item["description"], "order: string", self.function(item), read_only=item.get("read_only"),
                    requires_approval=item.get("requires_approval"), mutates=item.get("mutates"), secret_inputs=item.get("secret_inputs"),
                    max_result_chars=item.get("max_result_chars"))

    def tools(self, items: list) -> list[Tool]:
        return [self.tool(item) for item in items]

    def results_read(self) -> list:
        """The tool results of its own turn (after the last user message) each model request carried."""
        read = []
        for request in self.requests:
            last = max(index for index, message in enumerate(request.messages) if message["role"] == "user")
            read.append([message["content"] for message in request.messages[last:] if message["role"] == "tool"])
        return read

    def report(self) -> dict:
        """What the functions saw: the calls in order, the policy requests, the tools offered with the first model request, the tool
        results the last one carried, and what the session answered a function that called it."""
        with self.lock:
            offered = [tool["function"]["name"] for tool in self.requests[0].tools or []] if self.requests else []
            messages = self.requests[-1].messages if self.requests else []
            results = ["".join(part["text"] for part in message["content"]) for message in messages if message["role"] == "tool"]
            return {"calls": list(self.calls), "policy": list(self.policy), "offered": sorted(offered), "tool_results": results,
                    "event_types": [event["type"] for event in self.events], "session_calls": list(self.session_calls)}


def drive_fleet_job(spec: dict, store: Persistence) -> dict:
    """A turn launches a job of a fleet (the launch tool of `async_fleet.tool_definitions`). The job's function runs the same agent with the
    job's `delegation` once while the session is open and once after it was closed; `job` is what the fleet says of it."""
    observed, permissions = Observed(spec), []
    turned, ran, closed = threading.Event(), threading.Event(), threading.Event()

    def work(args: Any, _cancellation: Any) -> str:
        def run(prompt: str) -> str:
            return observed.agent(None).run(prompt, name="worker", delegation=python_host.wire(args["delegation"])).content

        if not turned.wait(WAIT):
            raise RuntimeError("the turn never ended")
        run("Get ready.")
        ran.set()
        if not closed.wait(WAIT):
            raise RuntimeError("the session was never closed")
        return run(args["prompt"])

    fleet = Fleet([Subagent("worker", "Works", work)])
    try:
        tools = python_host.call("async_fleet.tool_definitions", {"handle": fleet._handle()})["tools"]
        spec["operation_tools"] = [tool for tool in tools if tool["name"] == "launch_subagent"]
        session = observed.agent(store).start_session()
        try:
            turns = [turn(observed, session, prompt, [], permissions) for prompt in spec["prompts"]]
            turned.set()
            if not ran.wait(WAIT):
                raise RuntimeError("the job never ran")
        finally:
            session.close()
        closed.set()
        fleet.drain(timeout_seconds=WAIT)
        job = fleet.list()[0]
    finally:
        turned.set()
        closed.set()
        fleet.close()
    usage = job.usage
    return {"turns": turns, "permissions": permissions, "function_cancelled": False, **observed.report(),
            "model_requests": len(observed.requests),
            "job": {"status": job.status, "names_the_close": "the session that started this work is closed" in (job.error or ""), "prompt_tokens": usage.total.prompt_tokens}}


def outcome(call: Any) -> dict:
    """The answer of a run or a turn, or the code of the error it ended with."""
    try:
        answer = call()
    except IshError as error:
        return {"code": error.code}
    return {"content": answer.content, "stop_reason": answer.stop_reason}


def call_session(session: Any, call: dict) -> dict:
    """What the session answers one call of a function that runs in its turn: a value, or the code of the error."""
    try:
        if call["call"] == "config":
            return {"config": [{"key": option.key, "value": option.value} for option in session.config()]}
        if call["call"] == "set_mode":
            return {"mode": session.set_mode(call["mode"])}
        if call["call"] == "prompt":
            session.prompt(call["text"])
            return {"prompt": "started"}
    except IshError as error:
        return {"code": error.code}
    raise ValueError(f"unknown session call '{call['call']}'")


def turn(observed: Observed, session: Any, prompt: str, answers: list, permissions: list, stop: Any = None) -> dict:
    """One turn of a session read to its end; each permission request is recorded and gets the next of `answers`. `stop` is
    called while the function of the turn runs."""
    stream = session.prompt(prompt)
    for event in stream:
        if event.event_type == "permission_requested":
            permissions.append({"tool": event.data["tool"], "arguments": event.data["arguments"], "calls_before": list(observed.calls),
                                "options": [option["option_id"] for option in event.data["options"]]})
            session.answer_permission(event.data["request_id"], answers.pop(0))
        if stop is not None and event.event_type == "tool_start":
            if not observed.started.wait(WAIT):
                raise RuntimeError("the function never started")
            stop()
    return outcome(stream.result)


def session_options(spec: dict) -> dict:
    """The options of the case's session: the ones it gives, none by default."""
    return {name: spec[name] for name in ("mode", "interactive") if name in spec}


def drive_session(spec: dict, store: Persistence) -> dict:
    """Every prompt as a turn of one session."""
    observed, permissions, answers = Observed(spec), [], list(spec.get("answers", []))
    agent = observed.agent(store)
    session = observed.session = agent.start_session(**session_options(spec))
    if spec.get("drop_agent"):  # the session alone keeps the agent's functions
        del agent
        gc.collect()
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
                            "events": run.events == observed.events, "tool_results": run.results_read() == observed.results_read()}
    return out


def drive_stopped(spec: dict, store: Persistence) -> dict:
    """The first turn is stopped while its function runs, by a cancel or a close of the session (the drive's name); then the other prompts."""
    observed, closes, turns = Observed(spec), spec["drive"] == "close", []
    session = observed.agent(store).start_session()
    stop = session.close if closes else session.cancel
    for index, prompt in enumerate(spec["prompts"]):
        try:
            turns.append(turn(observed, session, prompt, [], [], None if index else stop))
        except IshError as error:
            turns.append({"code": error.code})
    cancelled = bool(observed.calls) and observed.cancelled.wait(WAIT)
    if not closes:
        session.close()
    return {"turns": turns, "permissions": [], "function_cancelled": cancelled, **observed.report()}


def drive_secret(spec: dict, folder: str) -> dict:
    """One turn whose model gives the function the token of the case's `secret`: the calls the function got, and the places that show the
    secret or its token: the events of the turn, its permission requests, the log of the session, the file of the store and the model's history."""
    observed, events, questions, log, answers = Observed(spec), [], [], [], list(spec.get("answers", []))
    path = os.path.join(folder, "sessions.db")
    with Persistence(path=path) as store, SecretMasker() as masker:
        observed.token = masker.register(spec["secret"])
        agent = observed.agent(store)
        agent.secret_masker = masker
        with agent.start_session(**session_options(spec)) as session:
            stream = session.prompt(spec["prompts"][0])
            for event in stream:
                (questions if event.event_type == "permission_requested" else events).append(json.dumps(event.data))
                if event.event_type == "permission_requested":
                    session.answer_permission(event.data["request_id"], answers.pop(0))
            with session.events() as stored:
                for entry in stored:
                    log.append(json.dumps(entry.payload))
                    if entry.kind == "turn_end":
                        break
    # the store's files: a committed row is in the write-ahead log until a checkpoint moves it, so the log is read first
    files = []
    for name in (path + "-wal", path):
        try:
            files.append(Path(name).read_bytes().decode("latin-1"))
        except FileNotFoundError:
            if name == path:  # only the log may be gone: the last connection to close removes it
                raise
    places = {"events": events, "file": files, "history": [json.dumps(request.messages) for request in observed.requests], "log": log, "questions": questions}

    def shown(text: str) -> list:
        return [place for place, texts in places.items() if any(text in item for item in texts)]

    return {"turn": outcome(stream.result), "calls": observed.calls, "secret_in": shown(spec["secret"]), "token_in": shown(observed.token)}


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


def drive_load(spec: dict, path: str) -> dict:
    """A session started by the first of `agents` (each a list of tools) and loaded by every later one, each with a store of its own on the
    same file; one prompt per agent."""
    turns, permissions, answers, ids, observed = [], [], list(spec.get("answers", [])), [], []
    for index, tools in enumerate(spec["agents"]):
        observed.append(Observed(spec))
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


def write_files(spec: dict, folder: str) -> str:
    """The folder of the case's sandbox, with its `files`."""
    root = os.path.join(folder, "work")
    for name, text in spec["files"].items():
        os.makedirs(os.path.dirname(os.path.join(root, name)), exist_ok=True)
        with open(os.path.join(root, name), "w", encoding="utf-8") as file:
            file.write(text)
    return root


def read_files(spec: dict, root: str) -> dict:
    """The text of each of the case's `files` now, None for one that is gone."""
    files: dict[str, str | None] = {}
    for name in spec["files"]:
        path = os.path.join(root, name)
        files[name] = None
        if os.path.exists(path):
            with open(path, encoding="utf-8") as file:
                files[name] = file.read()
    return files


def drive_moved_folder(spec: dict, folder: str) -> dict:
    """A session started in the folder `cwd`, which is then removed; each of `loads` loads it, with a `cwd` or none, and prompts it or is refused."""
    observed, root, loads = Observed(spec), write_files(spec, folder), []
    with Persistence(path=os.path.join(folder, "sessions.db")) as store, Sandbox(root_dir=root) as sandbox:
        agent = observed.agent(store)
        agent.sandbox = sandbox
        with agent.start_session(cwd=spec["cwd"]) as session:
            started = session.id()
        shutil.rmtree(os.path.join(root, spec["cwd"]))
        for load in spec["loads"]:
            try:
                session = agent.load_session(started, **({"cwd": load["cwd"]} if "cwd" in load else {}))
            except IshError as error:
                loads.append({"refused": error.code, "message_as_expected": error.message.startswith(load["refusal"]) and error.message.endswith(load.get("advice", ""))})
                continue
            with session:
                loads.append({"same_session": session.id() == started, "turn": turn(observed, session, load["prompt"], [], []),
                              "files": read_files(spec, root)})
    return {"loads": loads, "folder_came_back": os.path.exists(os.path.join(root, spec["cwd"])), "model_requests": len(observed.requests)}


def drive_folders(spec: dict, folder: str) -> dict:
    """An agent with a sandbox that holds `files`; for each of `cwds` a session with that folder and the prompt, or the refusal of its start."""
    observed, root, sessions = Observed(spec), write_files(spec, folder), []
    with Persistence(path=os.path.join(folder, "sessions.db")) as store, Sandbox(root_dir=root) as sandbox:
        agent = observed.agent(store)
        agent.sandbox = sandbox
        for start in spec["cwds"]:
            cwd = start["cwd"]
            try:
                session = agent.start_session(cwd=cwd)
            except IshError as error:
                sessions.append({"refused": error.code, "message_as_expected": error.message.startswith(start["refusal"])})
                continue
            with session:
                sessions.append(turn(observed, session, spec["prompts"][0], [], []))
    return {"sessions": sessions, "files": read_files(spec, root), "model_requests": len(observed.requests), "tool_results": observed.report()["tool_results"]}


DRIVES = {"fleet_job": drive_fleet_job, "session": drive_session, "cancel": drive_stopped, "close": drive_stopped, "two_sessions": drive_two_sessions}


def drive(spec: dict, folder: str) -> dict:
    path = os.path.join(folder, "sessions.db")
    if spec["drive"] == "load":
        return drive_load(spec, path)
    if spec["drive"] == "folders":
        return drive_folders(spec, folder)
    if spec["drive"] == "secret":
        return drive_secret(spec, folder)
    if spec["drive"] == "moved_folder":
        return drive_moved_folder(spec, folder)
    if spec["drive"] not in DRIVES:
        raise ValueError(f"unknown drive '{spec['drive']}'")
    with Persistence(path=path) as store:
        return DRIVES[spec["drive"]](spec, store)


def session_functions(case: dict) -> dict:
    """The observation of a `session_functions` case; an agent the SDK or Rust refuses gives the refusal's code and whether its message begins
    with the name of the case's `refused_member`."""
    spec = case["session"]
    os.makedirs(case["storage_path"], exist_ok=True)
    try:
        return drive(spec, case["storage_path"])
    except IshError as error:
        return {"refused": error.code, "names_the_member": "refused_member" in spec and error.message.startswith(f"{spec['refused_member']}: ")}
