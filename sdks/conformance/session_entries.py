"""The case kind `session_entries`: every session event and every session control, through the three ways into a session.

An SDK program drives a session itself (`Agent.start_session`), serves it over HTTP (`Agent.serve_http`) or over the Agent Client
Protocol on standard input and output (`Agent.serve_acp`). The runner of the SDK under test starts one of the three (`entry`); this
module is the client of all of them. It runs each row of the case's `rows` in a session of its own through each entry point, and
builds the session's log from what that entry point sent: the SDK's event stream, the frames of `GET .../events`, or the ACP messages
(`session/update`, `session/request_permission`, `_ish/session_event`, the prompt's answer; each has to be valid by the protocol's
schema, see acp_messages.py). The logs of a row have to be equal, payload
for payload, and gapless; the case's `expected` then holds the one log there is.

A row: `row` (its name), `steps`, and, only where an entry point has no such thing, `entries` with a `why`. A step is a list: `prompt`
(text), `until` (reads events until one of that kind), `asked` (waits until the model has a request of this row with that prompt),
`signal` (lets a scripted model answer go that waits for it), or a control (`cancel`, `answer_permission`, `set_mode`, `set_config`,
`end_job`, `close`, `load`). `shows` names the events whose payloads the expectation holds; of the others it holds the kinds. `beside`
names the kinds that something beside the turn writes (the watcher of background jobs), so that their place among the turn's events is
not fixed: they are compared after the others. `on` gives the `steps` of a system where the product offers something else by design
(like the case's `expected_on`). A new event kind or control is one more row. `agent`: members that the agent of this row has beside the case's (`subagent_definitions`);
rows with the same `agent` share a runner, so that what one adds changes no other row's requests. `forms: false`, on a row of ACP alone: its client
does not announce that it shows forms (`elicitation`).

What only one of the three has is a row of that entry point alone. Of ACP: `client` (the client capabilities its client announces
in `initialize`, and in `answers` the `fs/*` and `terminal/*` requests the agent has to make, in order, each with what the client
answers: `{"result": ...}`, `{"error": ...}` or null for never; the row then holds the requests, exactly), `mcp_servers` (the MCP
servers `session/new` passes, and the step `load` passes those it names: `stdio` is the suite's stand-in as a command, `http` the
mock's endpoint; the row, like one with `mcp_offers`, then holds the MCP tools each model request offered), `auth` (the row holds `authMethods` of `initialize`)
and the step `authenticate` (its whole answer). A row that does not `close` its session leaves it open beside the next row's. Of HTTP: the step
`reconnect` (drops the event stream and follows on with the header `Last-Event-ID`) and `resumed_after` (both the header and
`?after=` give, from that sequence on, the part of the log that follows it). `files` are written to the workspace before the
session starts, and `disk` names the files whose content the row holds afterwards. `auth_env_names` of a case is what its agent's
`serve_acp` is given, `environment` what the runner has in its variables.

`keyless`: the agent's model is given no API key and no endpoint, so it has the provider's own and, the harness starting every runner
without the provider's variables, no key: a turn ends before any request is sent.

A case with `tools` gives the agent functions of its own (see the runners' `session_functions`). They run in the runner's process, so
each writes its call to a file this module reads: a row then also holds the `calls` that reached a function and which of the tools
the model was `offered`. For them there are the steps `called` (waits until that call has reached its function) and `release` (lets the
functions return that wait for it, the behaviour `hold`), and the member `options` of a row: what its session is started with beside
the folder. With `model` as well, a function of the agent answers in the place of the model endpoint, which then gets no request.

`settings` is a case's settings file of the user; `$python` in a hook's command is the interpreter that runs this module. The option
`additional_folders` of a row names folders beside the workspace, which this module makes. The step `refused` (an error code, then a
control with its arguments) is a control that has to fail with that code.

`secret` is what a case registers with the agent's secret masker. Nothing the client or the model endpoint receives, nor the runner's
standard error, may hold it."""

from __future__ import annotations

import http.client
import itertools
import json
import os
import queue
import re
import shutil
import subprocess
import sys
import threading
import time
from pathlib import Path

import acp_messages

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))
import own_home  # noqa: E402

WAIT_SECONDS = 20
ENTRIES = ("sdk", "http", "acp")
ROW_OPTIONS = {"additional_folders", "commands", "interactive", "settings_files"}  # the members of a row's `options` that all six runners hand on
MCP_STAND_IN = Path(__file__).resolve().parent / "fixtures" / "mcp_stdio_server.py"
STATE_KINDS = ("available_commands", "session_info_changed", "usage", "plan", "plan_presented")  # what says how a session is now (Rust's list)
AUTH_TOKEN = "conformance"  # what every runner gives `Agent.serve_http`
#: Members whose value is another one in every run. What they are is not lost: `check_log` holds the ones that have to agree to it.
VOLATILE = {"job_id": "<job>", "pid": "<pid>", "started_at": "<time>", "request_id": "<request>", "duration_ms": "<time>", "latency_ms": "<time>",
            "trace_id": "<trace>", "log_path": "<log>", "delay_ms": "<time>", "compaction_id": "<compaction>", "created_at": "<time>", "rule_id": "<rule>", "run_id": "<run>", "from_session_id": "<source>"}

SECRET_TOKEN = re.compile(r"\[SECRET:[0-9a-f]{6}\]")  # what ish shows in the place of a secret: another one in every run

#: What `session/prompt` answers as `stopReason` for the `stop_reason` of the turn's end; any other reason answers with an error.
ACP_STOP_REASONS = {"end_turn": "end_turn", "empty_final": "end_turn", "length_error": "max_tokens", "max_turns": "max_turn_requests",
                    "cancelled": "cancelled", "refusal": "refusal"}


class Refused(AssertionError):
    """The entry point refused a call; `code` is the error code it said."""

    def __init__(self, message, code):
        super().__init__(message)
        self.code = code


class Entry:
    """A session through one entry point: `log` is what this client was sent of it, in the order it came."""

    def __init__(self, process, state, storage):
        self.process, self.state, self.storage = process, state, storage
        self.folder = os.path.join(storage, "workspace")  # what the sessions work in
        self.log, self.read, self.session_id = [], 0, None
        self.raw = []  # every line and body this client received, as it came
        self.requests_before = 0  # the model requests of the rows before this one
        self.options = {}  # what the row's session is started with beside its folder
        self.answered = []  # what the row's reading controls answered
        self.script = []  # the requests the agent still has to make of an ACP client, each with its answer
        self.requested = []  # the requests it made
        self.mcp = []  # the MCP servers the row's `session/new` passes
        self.mock_url = None
        self.calls_file = Path(storage) / "calls"

    def until(self, kind):
        """Take events until one of `kind` was read (each event is read once)."""
        deadline = time.monotonic() + WAIT_SECONDS
        while True:
            while self.read < len(self.log):
                self.read += 1
                if self.log[self.read - 1]["kind"] == kind:
                    return self.log[self.read - 1]
            if time.monotonic() > deadline:
                raise AssertionError(f"no {kind} within {WAIT_SECONDS} s, only {[event['kind'] for event in self.log]}")
            self.receive()

    def model_asked(self, text):
        """Wait until the model endpoint has a request of this row that holds the string `text`: the turn is then waiting for its answer."""
        deadline = time.monotonic() + WAIT_SECONDS
        while True:
            with self.state.lock:
                if any(json.dumps(text) in json.dumps(request) for request in self.state.requests[self.requests_before:]):
                    return
            if time.monotonic() > deadline:
                raise AssertionError(f"the model was not asked {text!r} within {WAIT_SECONDS} s")
            time.sleep(0.01)

    def calls(self):
        """The calls that reached the agent's own functions in this row, in order."""
        return self.calls_file.read_text(encoding="utf-8").splitlines() if self.calls_file.exists() else []

    def called(self, call):
        """Wait until `call` has reached its function."""
        deadline = time.monotonic() + WAIT_SECONDS
        while call not in self.calls():
            if time.monotonic() > deadline:
                raise AssertionError(f"no call {call!r} within {WAIT_SECONDS} s, only {self.calls()}")
            time.sleep(0.01)

    def settings_file(self, settings):
        """The folder's own settings file, which counts once the folder is trusted."""
        (Path(self.folder) / ".ish").mkdir()
        (Path(self.folder) / ".ish" / "settings.json").write_text(json.dumps(settings), encoding="utf-8")

    def other_folder(self):
        folder = Path(self.storage) / "other"
        folder.mkdir(exist_ok=True)
        return str(folder)

    def trusted(self):
        """What `set_trust` takes to trust what the last `trust_changed` showed."""
        shown = next(event["payload"] for event in reversed(self.log) if event["kind"] == "trust_changed")
        return {"path": shown["path"], "decision": "trusted", "content_hash": shown["content_hash"]}

    def release(self):
        self.calls_file.with_suffix(".release").touch()

    def forget(self):
        self.log, self.read = [], 0

    def history(self, before=None, limit=None):
        """A page of the past events; `before` names the page before the last one read."""
        wanted = {} if limit is None else {"limit": limit}
        if before == "previous":
            wanted["before"] = self.previous_first
        page = self.read_history(wanted)
        self.previous_first = page["first_sequence"]
        self.answered.append({"history": [[event["sequence"], event["kind"]] for event in page["events"]], "has_more": page["has_more"]})

    def search(self, query):
        found = self.read_search(query)["results"]
        self.answered.append({"search": [{"this_session": hit["session_id"] == self.session_id, "title": hit["title"],
                                          "matches": [[match["kind"], match.get("sequence"), match["snippet"]["text"]] for match in hit["matches"]]}
                                         for hit in found]})

    def job_output(self, shows):
        """Lets the job go on (its command waits for the file `go`) and reads its output from the start, once it has `shows`."""
        (Path(self.folder) / "go").touch()
        job, deadline = self.last("background_job_started", "job_id"), time.monotonic() + WAIT_SECONDS
        while shows not in (answer := self.read_job_output(job))["text"]:
            if time.monotonic() > deadline:
                raise AssertionError(f"the job's output is not {shows!r} within {WAIT_SECONDS} s: {answer}")
            time.sleep(0.01)
        self.answered.append({"job_output": {name: answer[name] for name in ("text", "position", "next_position", "end", "state")}})

    def remove_rule(self):
        """The one rule of the session's answers: it is the one the event told of, `rules` lists it, it is removed by its id,
        and a second removal finds nothing."""
        told = self.last("rules_changed", "rule")
        listed = self.listed_rules()
        if [rule["rule_id"] for rule in listed] != [told["rule_id"]]:
            raise AssertionError(f"rules lists {listed}, not the rule {told}")
        self.delete_rule(told["rule_id"])
        try:
            self.delete_rule(told["rule_id"])
        except Refused as refused:
            if refused.code != "item_not_found":
                raise AssertionError(f"removing a removed rule was refused, but not with item_not_found: {refused}") from refused
        else:
            raise AssertionError("removing a removed rule was not refused")
        if self.listed_rules():
            raise AssertionError("rules still lists the removed rule")

    def last(self, kind, member):
        return next(event["payload"][member] for event in reversed(self.log) if event["kind"] == kind)

    def lines(self):
        """The lines of the runner's standard output, read in a thread: reading one can time out."""
        received = queue.Queue()

        def read():
            for line in self.process.stdout:
                received.put(line)
            received.put(None)

        threading.Thread(target=read, daemon=True).start()
        return received

    def line(self, received):
        line = received.get(timeout=WAIT_SECONDS)
        if line is None:
            raise AssertionError(f"the runner ended (exit {self.process.wait(timeout=WAIT_SECONDS)})")
        self.raw.append(line)
        return json.loads(line)

    def write(self, value):
        self.process.stdin.write(json.dumps(value, separators=(",", ":")).encode() + b"\n")
        self.process.stdin.flush()

    def turn_ended(self):
        """What the turn's own channel says beside the log, once its `turn_end` was read; nothing where the log is that channel."""

    def settle(self):
        """Take what still has to come once the last step of a row is done."""


class SdkEntry(Entry):
    def __init__(self, *arguments):
        super().__init__(*arguments)
        self.received = self.lines()

    def call(self, what, **members):
        self.write({"do": what, **members})
        answer = self.line(self.received)
        if "ok" not in answer:
            raise Refused(f"{what} failed: {answer}", answer.get("code"))
        return answer["ok"]

    def receive(self):
        event = self.call("event")
        if event is None:
            raise AssertionError(f"the event stream ended after {[event['kind'] for event in self.log]}")
        self.log.append(event)

    def specs(self, names):
        """The stand-in MCP servers of `names` as a program gives them: a command, or the mock's endpoint over HTTP."""
        stand_in = {"stdio": {"transport": "stdio", "command": sys.executable, "args": [str(MCP_STAND_IN)]},
                    "http": {"transport": "http", "url": f"{self.mock_url}/mcp"}}
        return [{"name": f"{name}_tools", **stand_in[name]} for name in names]

    def start(self):
        servers = {"mcp_servers": self.specs(self.mcp)} if self.mcp else {}
        self.session_id = self.call("start", cwd=self.folder, **self.options, **servers)

    def load(self, mcp=None):
        """`mcp` None: the load names no list; otherwise the list it names, which may be empty."""
        servers = {} if mcp is None else {"mcp_servers": self.specs(mcp)}
        self.call("load", session_id=self.session_id, **servers)

    def prompt(self, text):
        self.call("prompt", text=text)

    def turn_ended(self):
        """The turn's stream (`AgentSession.prompt`) carries the events the log has of the turn."""
        turn = []
        while (event := self.call("turn_event")) is not None:
            turn.append(event)
        first = turn[0]["sequence"] if turn else 0
        logged = [(event["event_id"], event["kind"], event["payload"]) for event in self.log if event["sequence"] >= first][:len(turn)]
        same_turn("the prompt's stream", [(event["event_id"], event["event_type"], event["data"]) for event in turn], logged)

    def cancel(self):
        self.call("cancel")

    def answer_permission(self, option):
        self.call("answer_permission", request_id=self.last("permission_requested", "request_id"), option_id=option)

    def set_mode(self, mode):
        self.call("set_mode", mode=mode)
        self.read_controls()

    def read_controls(self):
        """The handle's other controls, so that a case that switches the mode, with functions of its own or without, calls each
        of them: what can be read, and a refusal of what is not there. Neither changes the session."""
        self.call("config")
        self.call("jobs")
        for call, members, code in (("set_config", {"key": "no_such_option", "value": "x"}, "unknown_option"),
                                    ("end_job", {"job_id": "no_such_job"}, "job_not_found")):
            try:
                self.call(call, **members)
            except Refused as refused:
                if refused.code != code:
                    raise AssertionError(f"{call} was refused, but not with {code}: {refused}") from refused
            else:
                raise AssertionError(f"{call} of what is not there was not refused")

    def set_config(self, key, value):
        self.call("set_config", key=key, value=value)

    def answer_question(self, *selected):
        self.call("answer_question", request_id=self.last("question_requested", "request_id"), selected=list(selected))

    def answer_in_words(self, text):
        self.call("answer_question", request_id=self.last("question_requested", "request_id"), text=text)

    def answer_plan(self, decision, mode=None, text=None):
        given = {name: value for name, value in (("mode", mode), ("text", text)) if value is not None}
        self.call("answer_plan", request_id=self.last("plan_presented", "request_id"), decision=decision, **given)

    def restore_checkpoint(self, restore):
        self.call("restore_checkpoint", checkpoint_id=self.last("checkpoint_created", "checkpoint_id"), restore=restore)

    def clear_checkpoint_files(self):
        self.call("clear_checkpoint_files")

    def listed_rules(self):
        return self.call("rules")

    def delete_rule(self, rule_id):
        self.call("delete_rule", rule_id=rule_id)

    def add_folder(self):
        self.call("add_folder", path=self.other_folder())

    def trust_folder(self):
        self.call("set_trust", **self.trusted())

    def fork(self, at=None):
        chosen = {"checkpoint_id": self.last("checkpoint_created", "checkpoint_id")} if at else {}
        self.session_id = self.call("fork", **chosen)  # the copy is open, and its source closed
        self.forget()

    def steer(self, text):
        self.call("enqueue", text=text, delivery="steer", message_id="m1")

    def end_job(self):
        job = self.last("background_job_started", "job_id")
        if [known["job_id"] for known in self.call("jobs")] != [job]:
            raise AssertionError(f"jobs does not list {job}")
        self.call("end_job", job_id=job)

    def close(self):
        self.call("close")

    def resume(self):
        self.call("load", session_id=self.session_id, after_sequence=self.log[-1]["sequence"])

    def set_title(self, title):
        self.call("set_title", title=title)

    def compact(self, instructions):
        self.call("compact", instructions=instructions)

    def read_history(self, wanted):
        return self.call("history", **wanted)

    def read_search(self, query):
        return self.call("search", query=query)

    def read_job_output(self, job):
        return self.call("job_output", job_id=job)


    # A program that sends back what a session told it: the runner reads the parts as the SDK's type and passes them on.
    def enqueue_parts(self, parts, message_id):
        self.call("enqueue_parts", parts=parts, message_id=message_id)

    def resend_queued(self, message_id, text):
        """The queued parts, and what `update_queued` answers to them with only the text part changed."""
        self.answered.append(self.call("resend_queued", message_id=message_id, text=text))

    def resend_restored(self):
        """The prompt the last checkpoint gives back, and the `turn_start` prompt of `prompt_parts` with it."""
        self.answered.append(self.call("resend_restored"))

    def update_parts(self, message_id, parts):
        self.call("update_parts", message_id=message_id, parts=parts)

    def prompt_parts(self, parts):
        self.call("prompt_parts", parts=parts)

    def reach(self, kind):
        """As `until`, for a turn whose stream the program does not hold."""
        self.until(kind)


class HttpEntry(Entry):
    def __init__(self, *arguments):
        super().__init__(*arguments)
        self.port = self.line(self.lines())["port"]
        self.events = self.turn = None

    def ask(self, method, path, body=None, stream=False, headers=None):
        connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=WAIT_SECONDS)
        connection.request(method, "/api/sessions" + path, None if body is None else json.dumps(body),
                           {"Content-Type": "application/json", "Authorization": f"Bearer {AUTH_TOKEN}", **(headers or {})})
        answer = connection.getresponse()
        if answer.status not in (200, 201):
            said = answer.read().decode()
            self.raw.append(said.encode())
            raise Refused(f"{method} {path} answered {answer.status}: {said}", json.loads(said).get("code"))
        if stream:
            return answer
        self.raw.append(answer.read())
        connection.close()
        return json.loads(self.raw[-1])

    def frame(self, stream):
        """The next Server-Sent Event of `stream` as its core event (comments are skipped), or None at the end."""
        fields = {}
        while line := stream.readline().decode():
            self.raw.append(line.encode())
            if line == "\n" and fields:
                event = json.loads(fields["data"])
                if (fields["event"], fields["id"]) != (event["kind"], str(event["sequence"])):
                    raise AssertionError(f"the frame's event and id are not its data's: {fields}")
                return event
            if ": " in line and not line.startswith(":"):
                name, value = line.rstrip("\n").split(": ", 1)
                fields[name] = value
        return None

    def receive(self):
        event = self.frame(self.events)
        if event is None:
            raise AssertionError(f"the event stream ended after {[event['kind'] for event in self.log]}")
        self.log.append(event)

    def follow(self, after=0):
        self.events = self.ask("GET", f"/{self.session_id}/events?after={after}", stream=True)

    def reconnect(self):
        """Drops the event stream, with whatever of it was not read yet, and follows on from the last event read."""
        last = self.log[-1]["sequence"]
        self.events.close()
        self.events = self.ask("GET", f"/{self.session_id}/events", stream=True, headers={"Last-Event-ID": str(last)})
        self.answered.append({"reconnected_with_last_event_id": last})

    def resumed_after(self, after):
        """A reader that says `after` in the header, and one that says it in the query, get the part of the log that follows it."""
        follows = [event for event in self.log if event["sequence"] > after]
        for how, path, headers in (("Last-Event-ID", "events", {"Last-Event-ID": str(after)}), ("?after=", f"events?after={after}", None)):
            stream = self.ask("GET", f"/{self.session_id}/{path}", stream=True, headers=headers)
            got = [self.frame(stream) for _ in follows]
            stream.close()
            if got != follows:
                raise AssertionError(f"a reader that resumes with {how} after {after} does not get what follows:\n{json.dumps(got)}\n"
                                     f"{json.dumps(follows)}")
        self.answered.append({"resumed_after": after, "got": [[event["sequence"], event["kind"]] for event in follows]})

    def start(self):
        self.session_id = self.ask("POST", "", {"options": {"cwd": self.folder, **self.options}})["session_id"]
        self.follow()

    def load(self):
        self.ask("POST", f"/{self.session_id}/load", {})
        self.follow()

    def prompt(self, text):
        self.turn = self.ask("POST", f"/{self.session_id}/prompt", {"text": text}, stream=True)

    def turn_ended(self):
        """The prompt's answer is the stream of the events the log has of the turn."""
        turn = []
        while (event := self.frame(self.turn)) is not None:
            turn.append(event)
        first = turn[0]["sequence"] if turn else 0
        same_turn("the prompt's answer", turn, [event for event in self.log if event["sequence"] >= first][:len(turn)])

    def cancel(self):
        self.ask("POST", f"/{self.session_id}/cancel")

    def answer_permission(self, option):
        self.ask("POST", f"/{self.session_id}/permissions/{self.last('permission_requested', 'request_id')}", {"option_id": option})

    def set_mode(self, mode):
        self.ask("PUT", f"/{self.session_id}/mode", {"mode": mode})

    def listed_rules(self):
        return self.ask("GET", f"/{self.session_id}/rules")["rules"]

    def delete_rule(self, rule_id):
        self.ask("DELETE", f"/{self.session_id}/rules/{rule_id}")

    def set_config(self, key, value):
        self.ask("PATCH", f"/{self.session_id}/config", {"key": key, "value": value})

    def answer_question(self, *selected):
        self.ask("POST", f"/{self.session_id}/questions/{self.last('question_requested', 'request_id')}", {"selected": list(selected)})

    def answer_in_words(self, text):
        self.ask("POST", f"/{self.session_id}/questions/{self.last('question_requested', 'request_id')}", {"text": text})

    def answer_plan(self, decision, mode=None, text=None):
        given = {name: value for name, value in (("mode", mode), ("text", text)) if value is not None}
        self.ask("POST", f"/{self.session_id}/plans/{self.last('plan_presented', 'request_id')}", {"decision": decision, **given})

    def restore_checkpoint(self, restore):
        checkpoint = self.last("checkpoint_created", "checkpoint_id")
        self.ask("POST", f"/{self.session_id}/checkpoints/{checkpoint}/restore", {"restore": restore})

    def clear_checkpoint_files(self):
        self.ask("POST", f"/{self.session_id}/checkpoints/clear_files")

    def add_folder(self):
        self.ask("POST", f"/{self.session_id}/folders", {"path": self.other_folder()})

    def trust_folder(self):
        self.ask("PUT", f"/{self.session_id}/trust", self.trusted())

    def fork(self, at=None):
        chosen = {"checkpoint_id": self.last("checkpoint_created", "checkpoint_id")} if at else None
        self.session_id = self.ask("POST", f"/{self.session_id}/fork", chosen)["session_id"]
        self.forget()
        self.load()  # HTTP copies the session and does not open the copy

    def steer(self, text):
        self.ask("POST", f"/{self.session_id}/queue", {"parts": [{"type": "text", "text": text}], "delivery": "steer", "message_id": "m1"})

    def end_job(self):
        job = self.last("background_job_started", "job_id")
        if [known["job_id"] for known in self.ask("GET", f"/{self.session_id}/jobs")["jobs"]] != [job]:
            raise AssertionError(f"GET jobs does not list {job}")
        self.ask("DELETE", f"/{self.session_id}/jobs/{job}")

    def close(self):
        self.ask("DELETE", f"/{self.session_id}")

    def resume(self):
        self.ask("POST", f"/{self.session_id}/load", {})
        self.follow(self.log[-1]["sequence"])

    def set_title(self, title):
        self.ask("PUT", f"/{self.session_id}/title", {"title": title})

    def compact(self, instructions):
        self.ask("POST", f"/{self.session_id}/compact", {"instructions": instructions})

    def read_history(self, wanted):
        query = "&".join(f"{name}={value}" for name, value in wanted.items())
        return self.ask("GET", f"/{self.session_id}/history?{query}")

    def read_search(self, query):
        return self.ask("POST", "/search", {"query": query})

    def read_job_output(self, job):
        return self.ask("GET", f"/{self.session_id}/jobs/{job}/output?position=0")


class AcpEntry(Entry):
    def __init__(self, *arguments, forms=True, capabilities=None):
        super().__init__(*arguments)
        self.received, self.answers, self.asked, self.count, self.prompted = self.lines(), {}, {}, 0, None
        self.taken_back = set()  # requests of the agent's that this client answered with a method of ish's own
        self.resumed = 0
        self.messages = acp_messages.Messages()
        announced = {"elicitation": {"form": {}}} if forms else {}  # without it a question is no request the client can answer
        announced.update(capabilities or {})
        self.initialized = self.request("initialize", protocolVersion=1, clientCapabilities=announced)
        version = self.initialized["protocolVersion"]
        if version != 1:
            raise AssertionError(f"the agent speaks version {version} of the protocol")

    def typed_prompts(self, later):
        """The session's first prompt, and `later`, each read by the SDK under test as the typed `turn_start` payload."""
        read = self.reader({"do": "typed_prompts", "session_id": self.session_id, "later": later})
        # a type a caller may also send holds the members it does not know in `extra` (Python and TypeScript read
        # the payload as it is): either way the member has to be there
        read["later"] = [{**{name: v for name, v in part.items() if name != "extra"}, **(part.get("extra") or {})}
                         for part in read["later"]]
        self.answered.append(read)

    def write(self, value):
        self.messages.check(True, value)
        super().write(value)

    def send(self, method, **params):
        self.count += 1
        self.write({"jsonrpc": "2.0", "id": self.count, "method": method, "params": params})
        return self.count

    def request(self, method, **params):
        sent = self.send(method, **params)
        while sent not in self.answers:
            self.receive()
        answer = self.answers.pop(sent)
        if "error" in answer:
            raise Refused(f"{method} failed: {answer['error']}", (answer["error"].get("data") or {}).get("code"))
        return answer["result"]

    def receive(self):
        message = self.line(self.received)
        self.messages.check(False, message)
        method, params = message.get("method"), message.get("params") or {}
        if method is None:
            self.answers[message["id"]] = message
            if message["id"] == self.prompted:
                # a turn that failed answers its prompt with an error: its events are in the error's data
                error = message.get("error")
                if error is None:
                    check_stop_reason(message["result"])
                self.extensions(error["data"]["details"] if error else message["result"]["_meta"]["ish"])
        elif method == "session/update":
            meta = params["update"].get("_meta", {}).get("ish", {})
            self.extensions({"ext": meta.get("ext", [])})
            self.deliver(core_event(meta["event"], params["update"], outcome=meta.get("outcome")))
        elif method == "elicitation/create":
            event = core_event(params["_meta"]["ish"]["event"], params)
            self.deliver(event)
            self.asked[event["payload"]["request_id"]] = message["id"]
        elif method == "session/request_permission":
            event = core_event(params["_meta"]["ish"]["event"], params["toolCall"], params["options"])
            if event["kind"] == "permission_requested" and "locations" not in params["_meta"]["ish"]["event"].get("extra", {}):
                # ACP has absolute paths, and this message does not say how the event had them: relative to the session's folder
                for location in event["payload"]["locations"]:
                    location["path"] = os.path.relpath(location["path"], self.folder)
            self.deliver(event)
            self.asked[event["payload"]["request_id"]] = message["id"]
        elif method == "$/cancel_request":
            if params["requestId"] not in self.taken_back:
                raise AssertionError(f"a request that this client did not answer elsewhere is taken back: {message}")
            self.taken_back.remove(params["requestId"])
        elif method == "_ish/session_event":
            self.deliver(params["event"])
        elif method.startswith(("fs/", "terminal/")):
            self.client_request(message)
        else:
            raise AssertionError(f"an ACP message this client does not know: {message}")

    def extensions(self, carrier):
        for event in carrier.get("ext", []):
            self.deliver(event)
        if "event" in carrier:
            self.deliver(carrier["event"])

    def client_request(self, message):
        """A request of the agent's for a file or a terminal of the client's: the next one of the row's script, which answers it."""
        method, params = message["method"], dict(message["params"])
        if params.pop("sessionId", None) != self.session_id:
            raise AssertionError(f"{method} is not of the row's session {self.session_id}: {message}")
        for name in ("path", "cwd"):
            if name in params:  # the system's separators, which the storage directory has too
                params[name] = params[name].replace(os.sep, "/")
        if "command" in params and Path(params["command"]).stem in ("bash", "sh"):  # which shell, the system says
            params["command"] = "<shell>"
        self.requested.append([method, params])
        if not self.script or self.script[0][0] != method:
            raise AssertionError(f"the agent asks {method} {params}, the row's script goes on with {self.script[:1]}")
        answer = self.script.pop(0)[1]
        if answer is not None:  # null: a client that never answers
            self.write({"jsonrpc": "2.0", "id": message["id"], **answer})

    def authenticate(self, method_id):
        sent = self.send("authenticate", methodId=method_id)
        while sent not in self.answers:
            self.receive()
        answer = self.answers.pop(sent)
        self.answered.append({"authenticate": method_id, **{name: answer[name] for name in ("result", "error") if name in answer}})

    def mcp_servers(self, names):
        stand_in = {"stdio": {"command": sys.executable, "args": [str(MCP_STAND_IN)], "env": []},
                    "http": {"type": "http", "url": f"{self.mock_url}/mcp", "headers": []}}
        return [{"name": f"{name}_tools", **stand_in[name]} for name in names]

    def start(self):
        folders = self.options.get("additional_folders", [])
        self.session_id = self.request("session/new", cwd=self.folder, mcpServers=self.mcp_servers(self.mcp),
                                       additionalDirectories=folders)["sessionId"]

    def load(self, mcp=()):
        self.request("session/load", sessionId=self.session_id, cwd=self.folder, mcpServers=self.mcp_servers(mcp))

    def resume(self):
        """ACP tells a client that resumes what holds now, with the events that said so; it replays nothing."""
        self.resumed = len(self.log)
        self.request("session/resume", sessionId=self.session_id, cwd=self.folder, mcpServers=[])

    def set_title(self, title):
        self.request("session/set_title", sessionId=self.session_id, title=title)

    def compact(self, instructions):
        self.request("_ish/session/compact", sessionId=self.session_id, instructions=instructions)

    def read_history(self, wanted):
        return self.request("_ish/session/history", sessionId=self.session_id, **wanted)

    def read_search(self, query):
        return self.request("_ish/session/search", query=query)

    def read_job_output(self, job):
        return self.request("_ish/session/jobs/output", sessionId=self.session_id, job_id=job, position=0)

    def prompt(self, text):
        self.settle()
        blocks = text if isinstance(text, list) else [{"type": "text", "text": text}]
        self.prompted = self.send("session/prompt", sessionId=self.session_id, prompt=blocks)

    def deliver(self, event):
        """What `session/resume` says of the session again is not a second event of the log."""
        earlier = next((known for known in self.log[:self.resumed] if known["sequence"] == event["sequence"]), None)
        if earlier is None:
            self.log.append(event)
        elif event["kind"] not in STATE_KINDS or earlier != event:
            raise AssertionError(f"session/resume replayed {event} of {earlier}")

    def forget(self):
        super().forget()
        self.resumed = 0

    def settle(self):
        """The prompt's answer carries events of its turn; that of a turn the close ended may come after `session_closed`."""
        while self.prompted is not None and self.prompted not in self.answers:
            self.receive()

    def cancel(self):
        self.write({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": self.session_id}})

    def answer_permission(self, option):
        request = self.asked.pop(self.last("permission_requested", "request_id"))
        self.write({"jsonrpc": "2.0", "id": request, "result": {"outcome": {"outcome": "selected", "optionId": option}}})

    def answer_form(self, content):
        request = self.asked.pop(self.last("question_requested", "request_id"))
        self.write({"jsonrpc": "2.0", "id": request, "result": {"action": "accept", "content": content}})

    def answer_question(self, *selected):
        """The form of a question with `multiple` takes a list, that of any other one id."""
        self.answer_form({"choice": list(selected) if self.last("question_requested", "multiple") else selected[0]})

    def answer_in_words(self, text):
        self.answer_form({"text": text})

    def answer_plan(self, decision, mode=None, text=None):
        """ACP has one permission-style option per way to answer a plan, and none that asks for changes: that answer is ish's
        own method, and the request that asked is then taken back (`$/cancel_request`)."""
        presented = self.last("plan_presented", "request_id")
        request = self.asked.pop(presented)
        if decision == "changes_requested":
            self.taken_back.add(request)
            self.request("_ish/session/plan/answer", sessionId=self.session_id, request_id=presented, decision=decision, text=text)
            return
        option = {("approved", "auto"): "approve_auto", ("approved", "ask"): "approve_ask", ("rejected", None): "reject"}[(decision, mode)]
        self.write({"jsonrpc": "2.0", "id": request, "result": {"outcome": {"outcome": "selected", "optionId": option}}})

    def restore_checkpoint(self, restore):
        checkpoint = self.last("checkpoint_created", "checkpoint_id")
        self.request("_ish/session/checkpoints/restore", sessionId=self.session_id, checkpoint_id=checkpoint, restore=restore)

    def clear_checkpoint_files(self):
        self.request("_ish/session/checkpoints/clear_files", sessionId=self.session_id)

    def listed_rules(self):
        return self.request("_ish/session/rules/list", sessionId=self.session_id)["rules"]

    def delete_rule(self, rule_id):
        self.request("_ish/session/rules/remove", sessionId=self.session_id, rule_id=rule_id)

    def add_folder(self):
        self.request("_ish/session/folders/add", sessionId=self.session_id, path=self.other_folder())

    def trust_folder(self):
        self.request("_ish/session/trust/set", sessionId=self.session_id, **self.trusted())

    def fork(self, at=None):
        chosen = {"checkpoint_id": self.last("checkpoint_created", "checkpoint_id")} if at else {}
        source, self.session_id = self.session_id, None
        self.session_id = self.request("_ish/session/fork", sessionId=source, **chosen)["session_id"]
        self.forget()
        self.load()

    def steer(self, text):
        self.request("_ish/session/queue/add", sessionId=self.session_id, parts=[{"type": "text", "text": text}], delivery="steer",
                     message_id="m1")

    def set_mode(self, mode):
        self.request("session/set_mode", sessionId=self.session_id, modeId=mode)

    def set_config(self, key, value):
        self.request("session/set_config_option", sessionId=self.session_id, configId=key, value=value)

    def end_job(self):
        job = self.last("background_job_started", "job_id")
        listed = self.request("_ish/session/jobs/list", sessionId=self.session_id)["jobs"]
        if [known["job_id"] for known in listed] != [job]:
            raise AssertionError(f"jobs/list does not list {job}")
        self.request("_ish/session/jobs/end", sessionId=self.session_id, job_id=job)

    def close(self):
        self.request("session/close", sessionId=self.session_id)


CLIENTS = {"sdk": SdkEntry, "http": HttpEntry, "acp": AcpEntry}


def same_turn(channel, turn, logged):
    if not turn or turn != logged:
        raise AssertionError(f"{channel} is not the turn's part of the log:\n{json.dumps(turn)}\n{json.dumps(logged)}")


def check_stop_reason(answer):
    """What a plain ACP client reads of a turn's end says what the turn's own event says."""
    ended = answer["_meta"]["ish"]["event"]["payload"]["stop_reason"]
    if answer["stopReason"] != ACP_STOP_REASONS.get(ended):
        raise AssertionError(f"a turn that ended with {ended} answers its prompt with stopReason {answer['stopReason']}")


def check_ended_call(update, outcome):
    """What a plain ACP client reads of a call's end: `completed` or `failed`, and the result as text."""
    if update["status"] != ("completed" if outcome == "completed" else "failed"):
        raise AssertionError(f"a call that ended as {outcome} has the status {update['status']}: {update}")
    texts = [item["content"]["text"] for item in update.get("content", []) if item["type"] == "content"]
    result = update.get("rawOutput", "")
    if "rawOutput" in update and not isinstance(result, str):  # another value than a text is shown as its JSON
        texts, result = [re.sub(r"\s", "", text) for text in texts], re.sub(r"\s", "", json.dumps(result, ensure_ascii=False))
    if texts != ([result] if "rawOutput" in update else []):
        raise AssertionError(f"the content of a call is not its result: {update}")


def core_event(meta, update, options=None, outcome=None):
    """The core event an ACP message stands for: what ACP has a member for is read from there, the rest from
    `_meta.ish.event`, and how a call ended from `_meta.ish.outcome` (ACP knows only completed and failed)."""
    kind, extra = meta["kind"], dict(meta.get("extra") or {})
    if "payload" in extra:  # the message holds little of the event, or shows it in other words
        check_shown(kind, update, extra["payload"])
        payload = extra["payload"]
    elif kind in ("token", "thought"):
        payload = {"text": update["content"]["text"], **extra}
    elif kind == "tool_start":
        payload = {"id": update["toolCallId"], "name": update["name"], "kind": update["kind"], "title": update["title"],
                   "arguments": update["rawInput"], "locations": update["locations"], **extra}
    elif kind in ("tool_update", "tool_end"):
        path = extra.pop("diff_path", None)
        # an update that only carries output names no locations
        payload = {"id": update["toolCallId"], **({"locations": update["locations"]} if "locations" in update else {}), **extra}
        if "output" in extra:
            shown = "".join(item["content"]["text"] for item in update["content"] if item["type"] == "content")
            if extra["output"]["text"] not in shown:
                raise AssertionError(f"the output shown is not the event's: {update} {extra}")
        if kind == "tool_end":
            check_ended_call(update, outcome)
            payload["status"] = outcome
        if "rawOutput" in update:
            payload.update(kind=update["kind"], result=update["rawOutput"])
        for item in update.get("content", []):
            if item["type"] == "diff":
                payload["diff"] = {"path": path or item["path"], "old_text": item.get("oldText"), "new_text": item["newText"]}
    elif kind == "plan":
        payload = {"entries": update["entries"]}
    elif kind == "mode_changed":
        payload = {"mode": update["currentModeId"], **extra}
    elif kind == "turn_start":  # of a replay
        payload = {"prompt": [update["content"]], **extra}
    elif kind == "available_commands":
        payload = extra
    elif kind == "permission_requested":
        plain = [{"option_id": option["optionId"], "name": option["name"], "kind": option["kind"]} for option in options]
        # ish's own copy adds the rules an answer would keep
        offered = extra.get("options", plain)
        if [{name: option[name] for name in ("option_id", "name", "kind")} for option in offered] != plain:
            raise AssertionError(f"the options shown are not the event's: {plain} {offered}")
        payload = {**extra, "tool_call_id": update["toolCallId"], "tool": update["name"], "title": update["title"],
                   "kind": update["kind"], "arguments": update["rawInput"], "locations": extra.get("locations", update["locations"]),
                   "options": offered}
    else:
        raise AssertionError(f"no ACP message of ish stands for {kind}")
    return {"event_id": meta["event_id"], "sequence": meta["sequence"], "kind": kind, "payload": payload, "time_ms": meta["time_ms"]}


def check_shown(kind, update, payload):
    """What a plain ACP client reads of the context's size says what the event says."""
    if kind == "usage" and (update["used"], update["size"]) != (payload["context_used"], payload["context_window"]):
        raise AssertionError(f"the usage shown is not the event's: {update} {payload}")


def check_log(log, session_id):
    """The log in order: gapless from 1, each event once and under its own id, a turn's end naming the turn its start opened."""
    log = sorted(log, key=lambda event: event["sequence"])
    if [event["sequence"] for event in log] != list(range(1, len(log) + 1)):
        raise AssertionError(f"the sequence has a gap or a repeat: {[(event['sequence'], event['kind']) for event in log]}")
    turn = None
    for event in log:
        if event["event_id"] != f"{session_id}:{event['sequence']:016x}":
            raise AssertionError(f"event {event['sequence']} has the id {event['event_id']}")
        if event["kind"] == "turn_start":
            turn = event["payload"].get("turn_id")
        elif event["kind"] == "turn_end" and turn not in (None, event["payload"]["turn_id"]):
            raise AssertionError(f"turn {turn} ends as {event['payload']['turn_id']}")
    return log


def of_every_system(event):
    """The payload of `event` without what the confinement of commands is on this system."""
    if event["kind"] != "sandbox_state":
        return event["payload"]
    return {name: value if name in ("mode", "write_roots") else "<system>" for name, value in event["payload"].items()}


def comparable(value, storage):
    """`value` without what is another one in every run: ids, times and the storage directory."""
    if isinstance(value, dict):
        return {name: VOLATILE[name] if name in VOLATILE and item is not None else comparable(item, storage)
                for name, item in value.items() if name != "turn_id"}
    if isinstance(value, list):
        return [comparable(item, storage) for item in value]
    return SECRET_TOKEN.sub("[SECRET:<token>]", value.replace(storage, "<storage>")) if isinstance(value, str) else value


def first_difference(one, other):
    return next(pair for pair in itertools.zip_longest(one, other) if pair[0] != pair[1])


def check_secret(secret, places):
    """`places`: where the bytes are from, and the bytes."""
    for place, received in places:
        if secret.encode() in received:
            raise AssertionError(f"the secret is in {place}: {received.decode('utf-8', 'replace')[:500]}")


def run_row(entry, row, case, errors):
    """`errors` is the file of the runner's standard error."""
    if unknown := set(row.get("options", {})) - ROW_OPTIONS:
        raise AssertionError(f"not every runner hands on the options {sorted(unknown)}")
    entry.forget()
    entry.answered, entry.requested = [], []
    entry.script = list(row.get("client", {}).get("answers", []))
    entry.mcp = row.get("mcp_servers", [])
    with entry.state.lock:
        entry.requests_before = len(entry.state.requests)
    for left in Path(entry.folder).iterdir():  # no row finds another one's files
        shutil.rmtree(left) if left.is_dir() else left.unlink()
    for left in (entry.calls_file, entry.calls_file.with_suffix(".release")):
        left.unlink(missing_ok=True)
    # an ACP session always has commands, so every session asks for them: the three logs are then one
    entry.options = {"commands": True, **row.get("options", {})}
    if "additional_folders" in entry.options:
        entry.options["additional_folders"] = [os.path.join(entry.storage, name) for name in entry.options["additional_folders"]]
        for folder in entry.options["additional_folders"]:
            os.mkdir(folder)
    for name, content in row.get("files", {}).items():
        Path(entry.folder, name).write_text(content, encoding="utf-8")
    entry.start()
    for name, *arguments in row["steps"]:
        if name == "signal":
            entry.state.signal(*arguments).set()
        elif name == "asked":
            entry.model_asked(*arguments)
        elif name == "refused":
            code, call, *arguments = arguments
            try:
                getattr(entry, call)(*arguments)
            except Refused as error:
                if error.code != code:
                    raise AssertionError(f"{call} {arguments} was refused, but not with {code}: {error}") from error
            else:
                raise AssertionError(f"{call} {arguments} was not refused")
        elif name == "until":
            entry.until(*arguments)
            if arguments == ["turn_end"]:
                entry.turn_ended()
        else:
            if name == "load":
                entry.forget()
            if name == "fork":
                source = entry.session_id
            getattr(entry, name)(*arguments)
    entry.settle()
    if entry.script:
        raise AssertionError(f"the agent did not ask the client for {[name for name, _ in entry.script]}")
    for event in entry.log:
        if event["kind"] == "session_forked" and event["payload"]["from_session_id"] != source:
            raise AssertionError(f"the copy of {source} says it is one of {event['payload']['from_session_id']}")
    log = [[event["kind"], comparable(of_every_system(event), entry.storage)] for event in check_log(entry.log, entry.session_id)]
    with entry.state.lock:
        requests = entry.state.requests[entry.requests_before:]
    if "secret" in case:
        check_secret(case["secret"], [*(("what the entry point sent", line) for line in entry.raw),
                                      *(("a model request", json.dumps(request).encode()) for request in requests),
                                      ("the runner's standard error", Path(errors).read_bytes())])
    seen = {"model_requests": len(requests)}
    if entry.answered:
        seen["answers"] = comparable(entry.answered, entry.storage)
    if entry.requested:
        seen["client_requests"] = comparable(entry.requested, entry.storage.replace(os.sep, "/"))
    if "mcp_servers" in row or row.get("mcp_offers"):
        seen["mcp_offered"] = [[tool["function"]["name"] for tool in request.get("tools", []) if "mcp" in tool["function"]["name"]]
                               for request in requests]
    if row.get("auth"):
        seen["auth_methods"] = entry.initialized["authMethods"]
    if "disk" in row:
        paths = {name: Path(entry.folder, name) for name in row["disk"]}
        seen["disk"] = {name: path.read_text(encoding="utf-8") if path.exists() else None for name, path in paths.items()}
    if "tools" in case:
        seen["calls"] = entry.calls()
        if "model" not in case:
            offered = {tool["function"]["name"] for tool in requests[0].get("tools", [])} if requests else set()
            seen["offered"] = [tool["name"] for tool in case["tools"] if tool["name"] in offered]
    return sorted(log, key=lambda event: event[0] in row.get("beside", [])), seen


def acp_server(row):
    """What the ACP server a row runs on is started and initialized with: rows that differ in it have one of their own."""
    return (bool(row.get("options", {}).get("settings_files")), row.get("forms", True),
            json.dumps(row.get("client", {}).get("capabilities", {}), sort_keys=True))


def run_entry(sdk, case, name, tools, server_of=(False, True, "{}"), place=None):
    """The logs of the rows of `case` that entry point `name` has, each with what the model and the agent's functions saw of it, in one
    process of the SDK's runner. An ACP client cannot ask for the settings files, the server is started with them: the rows that want
    them (`settings_files`) have a server of their own, as do those whose client announces no `forms` or other capabilities
    (`server_of`, see `acp_server`)."""
    settings_files, forms, capabilities = server_of
    rows = [row for row in case["rows"] if name in row.get("entries", ENTRIES) and (name != "acp" or acp_server(row) == server_of)]
    if not rows:
        return {}
    place = place or name
    storage = str(Path(case["storage_path"]) / place)
    os.makedirs(os.path.join(storage, "workspace"))
    storage = os.path.realpath(storage)
    served = {**case, "entry": name, "settings_files": settings_files, "storage_path": storage, "workspace": os.path.join(storage, "workspace"),
              "calls_file": os.path.join(storage, "calls")}
    served.pop("expected")
    if "settings" in case:
        settings = json.dumps(served.pop("settings")).replace('"$python"', json.dumps(sys.executable))
        Path(storage, "settings.json").write_text(settings, encoding="utf-8")
    server, state, url = tools.start_mock(served)
    env = {**os.environ, "ISH_CONFORMANCE_MOCK_URL": url, "ISH_NATIVE_LIBRARY": str(tools.case_library(case)), "DOTNET_ROLL_FORWARD": "Major",
           "PYTHONPATH": str(tools.ROOT / "sdks" / "python" / "src"), "ISH_CONFORMANCE_CASE_JSON": json.dumps(served, separators=(",", ":"))}
    # The Java and C# runners read the description beside this file when they start, whatever the case.
    env["ISH_CONFORMANCE_FILLED_MEMBERS"] = str(tools.HERE / "filled_members.json")
    env.update(own_home.variables(os.path.join(storage, "home")))
    tools.scrub_credentials(env)
    env.update(case.get("environment", {}))
    env.pop("ISH_CONFORMANCE_CASE_FILE", None)
    errors_path = Path(case["storage_path"]) / f"{place}.stderr"
    errors = open(errors_path, "wb")
    process = tools._tool_Popen(tools.command_for(sdk, case), cwd=tools.ROOT, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                stderr=errors, start_new_session=os.name != "nt")
    row = None
    try:
        announced = {"forms": forms, "capabilities": json.loads(capabilities)} if name == "acp" else {}
        entry, logs = CLIENTS[name](process, state, storage, **announced), {}
        entry.mock_url = url
        if name == "acp":
            entry.reader = lambda call: ask_sdk(sdk, case, served, env, tools, call, errors)
        for row in rows:
            logs[row["row"]] = run_row(entry, row, case, errors_path)
        row = None
        process.stdin.close()
        if process.wait(timeout=WAIT_SECONDS) != 0:
            raise AssertionError(f"the runner exited {process.returncode}")
        if "secret" in case:
            check_secret(case["secret"], [("the runner's standard error", errors_path.read_bytes())])
        return logs
    except Exception as error:
        raise AssertionError(f"{sdk}/{case['id']}: {name}{', row ' + row['row'] if row else ''}: {type(error).__name__}: {error}\n"
                             f"{errors_path.read_text('utf-8', 'replace')[-2000:]}") from error
    finally:
        if process.poll() is None:
            tools.kill_tree(process)
        errors.close()
        server.shutdown()
        server.server_close()


def ask_sdk(sdk, case, served, env, tools, call, errors):
    """One call of the SDK entry, in a process of its own over the same store."""
    env = {**env, "ISH_CONFORMANCE_CASE_JSON": json.dumps({**served, "entry": "sdk"}, separators=(",", ":"))}
    process = tools._tool_Popen(tools.command_for(sdk, case), cwd=tools.ROOT, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                stderr=errors, start_new_session=os.name != "nt")
    try:
        entry = SdkEntry(process, None, served["storage_path"])
        answer = entry.call(call.pop("do"), **call)
        process.stdin.close()
        if process.wait(timeout=WAIT_SECONDS) != 0:
            raise AssertionError(f"the runner that reads the session exited {process.returncode}")
        return answer
    finally:
        if process.poll() is None:
            tools.kill_tree(process)


def run_session_entries(sdk, case, tools):
    """Every row through its entry points. Returns the observation: for each row the kinds of its log, the payloads of the events it
    shows, the number of requests the model received and, for an agent with functions of its own, their calls and the tools offered.
    `tools` is run.py's module (its mock model and its way to start a runner)."""
    system = tools.this_system()
    case = {**case, "rows": [{**row, **row.get("on", {}).get(system, {})} for row in case["rows"]]}
    logs = {name: {} for name in ENTRIES}
    # rows whose agent has more than the case's (their `agent`) run in runners of their own
    for number, agent in enumerate(sorted({json.dumps(row.get("agent", {}), sort_keys=True) for row in case["rows"]})):
        of_agent = {**case, **json.loads(agent), "rows": [row for row in case["rows"] if json.dumps(row.get("agent", {}), sort_keys=True) == agent]}
        for name in ENTRIES:
            if name != "acp":
                logs[name].update(run_entry(sdk, of_agent, name, tools, place=f"{name}-{number}"))
        for index, server_of in enumerate(sorted({acp_server(row) for row in of_agent["rows"] if "acp" in row.get("entries", ENTRIES)})):
            logs["acp"].update(run_entry(sdk, of_agent, "acp", tools, server_of, f"acp-{number}-{index}"))
    observed = {}
    for row in case["rows"]:
        name, entries = row["row"], row.get("entries", ENTRIES)
        first, seen = logs[entries[0]][name]
        for other in entries[1:]:
            log, others = logs[other][name]
            if others != seen:
                raise AssertionError(f"{sdk}/{case['id']}: row {name}: model and functions saw {seen} through {entries[0]}, {others} through {other}")
            if log != first:
                raise AssertionError(f"{sdk}/{case['id']}: row {name}: {entries[0]} and {other} sent different events; the first that "
                                     f"differs:\n" + "\n".join(json.dumps(event) for event in first_difference(first, log)))
        observed[name] = {"kinds": [kind for kind, _ in first], "shown": [event for event in first if event[0] in row["shows"]], **seen}
    return observed
